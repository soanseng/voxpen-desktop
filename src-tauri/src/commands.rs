use serde::Serialize;
use tauri::Emitter;
use tauri_plugin_store::StoreExt;

use voxpen_core::dictionary::DictionaryEntry;
use voxpen_core::history::{TranscriptionEntry, TranscriptionStatus};
use voxpen_core::licensing::types::{
    CategorizedUsageStatus, LicenseInfo, LicenseTier, UsageCategory,
};
use voxpen_core::pipeline::controller::PipelineConfig;
use voxpen_core::pipeline::prompts;
use voxpen_core::pipeline::settings::Settings;
use voxpen_core::pipeline::state::{Language, TonePreset};

use crate::state::AppState;

/// Build a PipelineConfig from the current Settings.
/// API keys are resolved at call time by the providers, so they stay None here.
fn config_from_settings(settings: &Settings) -> PipelineConfig {
    PipelineConfig {
        groq_api_key: None, // resolved by provider at call time
        language: settings.stt_language.clone(),
        stt_model: settings.stt_model.clone(),
        refinement_enabled: settings.refinement_enabled,
        llm_api_key: None, // resolved by provider at call time
        llm_model: settings.refinement_model.clone(),
        voice_commands_enabled: settings.voice_commands_enabled,
    }
}

fn stt_base_url_for_settings(settings: &Settings) -> String {
    if settings.stt_provider == "custom" {
        if !settings.stt_custom_base_url.trim().is_empty() {
            return settings.stt_custom_base_url.clone();
        }
        if !settings.custom_base_url.trim().is_empty() {
            return settings.custom_base_url.clone();
        }
    }

    voxpen_core::api::groq::base_url_for_provider(&settings.stt_provider).to_string()
}

/// Open a URL in the system's default browser.
///
/// Tauri's webview CSP blocks `window.open()` for external URLs,
/// so the frontend must delegate to this Rust command instead.
#[tauri::command]
pub async fn open_url(url: String) -> Result<(), String> {
    open::that(&url).map_err(|e| e.to_string())
}

/// Change a hotkey at runtime. `kind` is "ptt", "toggle", "edit", or "listen_command".
#[tauri::command]
pub async fn set_hotkey(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    shortcut: String,
    kind: String,
) -> Result<(), String> {
    // Empty shortcut is only invalid for ptt and toggle; optional feature hotkeys can be empty.
    if shortcut.trim().is_empty() && kind != "edit" && kind != "listen_command" {
        return Err("Hotkey cannot be empty".to_string());
    }
    if kind == "listen_command"
        && !shortcut.trim().is_empty()
        && !crate::hotkey::is_combo_shortcut(&shortcut)
    {
        return Err("Listen command hotkey must be a key combination".to_string());
    }

    // Update in-memory settings first
    let mut s = state.settings.lock().await;
    match kind.as_str() {
        "ptt" => s.hotkey_ptt = shortcut.clone(),
        "toggle" => s.hotkey_toggle = shortcut.clone(),
        "edit" => s.hotkey_edit = shortcut.clone(),
        "listen_command" => s.hotkey_listen_command = shortcut.clone(),
        _ => return Err(format!("Unknown hotkey kind: {kind}")),
    }
    let settings_clone = s.clone();
    drop(s);

    // Re-register all hotkeys
    let mut mgr = state.hotkey_manager.lock().await;
    mgr.register_all(
        &app,
        &settings_clone.hotkey_ptt,
        &settings_clone.hotkey_toggle,
        &settings_clone.hotkey_edit,
        settings_clone.listen_command_enabled,
        &settings_clone.hotkey_listen_command,
    )?;
    drop(mgr);

    // Persist to store
    let store = app.store("settings.json").map_err(|e| e.to_string())?;
    let value = serde_json::to_value(&settings_clone).map_err(|e| e.to_string())?;
    store.set("settings", value);
    store.save().map_err(|e| e.to_string())?;

    Ok(())
}

/// Load settings from Tauri store, falling back to defaults.
/// Also syncs the loaded settings to shared in-memory state.
#[tauri::command]
pub async fn get_settings(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<Settings, String> {
    let store = app.store("settings.json").map_err(|e| e.to_string())?;
    let settings = match store.get("settings") {
        Some(value) => serde_json::from_value(value.clone()).map_err(|e| e.to_string())?,
        None => Settings::default(),
    };

    // Sync to shared settings so providers use the latest values
    *state.settings.lock().await = settings.clone();

    // Sync pipeline controller config (refinement_enabled, language, models)
    let mut ctrl = state.controller.lock().await;
    ctrl.update_config(config_from_settings(&settings));
    drop(ctrl);

    Ok(settings)
}

/// Save settings to Tauri store and sync to shared in-memory state.
#[tauri::command]
pub async fn save_settings(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    settings: Settings,
) -> Result<(), String> {
    if settings.listen_command_enabled
        && !settings.hotkey_listen_command.trim().is_empty()
        && !crate::hotkey::is_combo_shortcut(&settings.hotkey_listen_command)
    {
        return Err("Listen command hotkey must be a key combination".to_string());
    }

    let store = app.store("settings.json").map_err(|e| e.to_string())?;
    let value = serde_json::to_value(&settings).map_err(|e| e.to_string())?;
    store.set("settings", value);
    store.save().map_err(|e| e.to_string())?;

    // Sync to shared settings so providers use the latest values
    let hotkeys_changed = {
        let mut shared = state.settings.lock().await;
        let changed = shared.hotkey_ptt != settings.hotkey_ptt
            || shared.hotkey_toggle != settings.hotkey_toggle
            || shared.hotkey_edit != settings.hotkey_edit
            || shared.listen_command_enabled != settings.listen_command_enabled
            || shared.hotkey_listen_command != settings.hotkey_listen_command;
        *shared = settings.clone();
        changed
    };

    // Sync pipeline controller config (refinement_enabled, language, models)
    let mut ctrl = state.controller.lock().await;
    ctrl.update_config(config_from_settings(&settings));
    drop(ctrl);

    // Update local whisper model path and language when provider is "local"
    #[cfg(feature = "local-whisper")]
    if settings.stt_provider == "local" {
        if let Some(model) = voxpen_core::whisper::models::model_by_id(&settings.stt_model) {
            let path = voxpen_core::whisper::models::model_path(&state.models_dir, model.filename);
            state.local_stt.set_model_path(path);
        }
        state.local_stt.set_language(settings.stt_language.clone());
    }

    if hotkeys_changed {
        let mut mgr = state.hotkey_manager.lock().await;
        mgr.register_all(
            &app,
            &settings.hotkey_ptt,
            &settings.hotkey_toggle,
            &settings.hotkey_edit,
            settings.listen_command_enabled,
            &settings.hotkey_listen_command,
        )?;
    }

    Ok(())
}

/// Save an API key to encrypted store.
#[tauri::command]
pub async fn save_api_key(
    app: tauri::AppHandle,
    provider: String,
    key: String,
) -> Result<(), String> {
    let store = app.store("secrets.json").map_err(|e| e.to_string())?;
    let store_key = format!("{}_api_key", provider);
    store.set(&store_key, serde_json::Value::String(key));
    store.save().map_err(|e| e.to_string())?;
    Ok(())
}

/// Return a masked preview of the stored API key, or null if not configured.
///
/// Masking: first 4 chars + "····" + last 4 chars (e.g. "gsk-····abc4").
/// Keys shorter than 12 chars get "****" instead.
#[tauri::command]
pub async fn get_api_key_status(
    app: tauri::AppHandle,
    provider: String,
) -> Result<Option<String>, String> {
    let store = app.store("secrets.json").map_err(|e| e.to_string())?;
    let store_key = format!("{}_api_key", provider);
    let masked = store
        .get(&store_key)
        .and_then(|v| v.as_str().map(String::from))
        .filter(|k| !k.is_empty())
        .map(|k| {
            if k.len() >= 12 {
                format!("{}····{}", &k[..4], &k[k.len() - 4..])
            } else {
                "****".to_string()
            }
        });
    Ok(masked)
}

/// Probe the default input (microphone) device and return its name.
///
/// Returns the device name on success, or an error string describing why
/// the microphone is unavailable (no device, permission denied, etc.).
#[tauri::command]
pub async fn check_microphone() -> Result<String, String> {
    // cpal device enumeration is blocking — run off the async executor
    tokio::task::spawn_blocking(|| {
        use cpal::traits::{DeviceTrait, HostTrait};
        let host = cpal::default_host();
        let device = host
            .default_input_device()
            .ok_or_else(|| "No microphone found. Please connect a microphone.".to_string())?;
        let name = device.name().unwrap_or_else(|_| "Unknown device".to_string());
        // Use the device's preferred config — avoids "unsupported config"
        // on Windows devices that don't natively support 16 kHz mono.
        let default_cfg = device
            .default_input_config()
            .map_err(|e| format!("Cannot access microphone: {e}"))?;
        let config = cpal::StreamConfig {
            channels: default_cfg.channels(),
            sample_rate: default_cfg.sample_rate(),
            buffer_size: cpal::BufferSize::Default,
        };
        // Try building a short-lived stream to verify permissions
        let stream = device
            .build_input_stream(
                &config,
                |_data: &[i16], _: &cpal::InputCallbackInfo| {},
                |_err| {},
                None,
            )
            .map_err(|e| {
                let msg = e.to_string().to_lowercase();
                if msg.contains("access") || msg.contains("denied") || msg.contains("0x80070005") || msg.contains("not activated") {
                    format!("Microphone access denied. Please enable in Settings > Privacy > Microphone. ({e})")
                } else {
                    format!("Microphone error: {e}")
                }
            })?;
        drop(stream);
        Ok(name)
    })
    .await
    .map_err(|e| format!("check failed: {e}"))?
}

/// Test an API key by making a minimal transcription request.
#[tauri::command]
pub async fn test_api_key(provider: String, key: String) -> Result<bool, String> {
    use voxpen_core::api::groq::{self, SttConfig};
    use voxpen_core::pipeline::state::Language;

    // Send a tiny silent WAV to validate the API key
    let silent_pcm: Vec<i16> = vec![0; 16000]; // 1 second of silence
    let wav_data = voxpen_core::audio::encoder::pcm_to_wav(&silent_pcm);
    let model = match provider.as_str() {
        "groq" => groq::DEFAULT_STT_MODEL,
        "openai" => "whisper-1",
        _ => return Err(format!("unsupported provider: {provider}")),
    };

    let config = SttConfig {
        api_key: key,
        model: model.to_string(),
        language: Language::Auto,
        response_format: "verbose_json".to_string(),
        prompt_override: None,
    };

    match groq::transcribe_file(&config, &wav_data, "recording.wav", "audio/wav", &provider).await {
        Ok(_) => Ok(true),
        Err(voxpen_core::error::AppError::ApiKeyMissing(_)) => Ok(false),
        Err(_) => Ok(true), // Non-auth errors mean the key itself is valid
    }
}

/// Test the current Speech provider/base URL/model with a tiny WAV request.
#[tauri::command]
pub async fn test_speech_provider(
    app: tauri::AppHandle,
    settings: Settings,
) -> Result<String, String> {
    use voxpen_core::api::groq::SttConfig;

    let api_key = crate::state::get_stt_api_key_from_handle(&app, &settings.stt_provider)
        .map_err(|e| e.to_string())?;
    let config = SttConfig {
        api_key,
        model: settings.stt_model.clone(),
        language: settings.stt_language.clone(),
        response_format: "json".to_string(),
        prompt_override: None,
    };
    let silent_pcm: Vec<i16> = vec![0; 16_000];
    let wav_data = voxpen_core::audio::encoder::pcm_to_wav(&silent_pcm);
    let base_url = stt_base_url_for_settings(&settings);

    voxpen_core::api::groq::transcribe_file_with_segments_base_url(
        &config,
        &wav_data,
        "voxpen-test.wav",
        "audio/wav",
        &settings.stt_provider,
        &base_url,
    )
    .await
    .map(|_| "Speech provider responded.".to_string())
    .map_err(|e| e.to_string())
}

/// Test the current Refinement provider/base URL/model with a short edit request.
#[tauri::command]
pub async fn test_refinement_provider(
    app: tauri::AppHandle,
    settings: Settings,
) -> Result<String, String> {
    use voxpen_core::api::groq::{self, ChatConfig};
    use voxpen_core::pipeline::refine;
    use voxpen_core::pipeline::state::Language;

    let api_key = crate::state::get_api_key_from_handle(&app, &settings.refinement_provider)
        .map_err(|e| e.to_string())?;
    let config = ChatConfig {
        api_key,
        model: settings.refinement_model.clone(),
        temperature: groq::LLM_TEMPERATURE,
        max_tokens: 128,
    };

    let text = refine::refine(
        "今天天氣很好我想去公圜散步",
        &config,
        &Language::Chinese,
        &[],
        &settings.refinement_prompt,
        &settings.tone_preset,
        &settings.refinement_provider,
        &settings.custom_base_url,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;

    if text.trim().is_empty() {
        return Err("Provider returned an empty response.".to_string());
    }

    Ok(text)
}

/// Get transcription history with pagination.
#[tauri::command]
pub async fn get_history(
    state: tauri::State<'_, AppState>,
    limit: u32,
    offset: u32,
) -> Result<Vec<TranscriptionEntry>, String> {
    state.history.query(limit, offset)
}

/// Export every history entry as a string (`"json"` or `"txt"`), newest first.
#[tauri::command]
pub async fn export_history(
    state: tauri::State<'_, AppState>,
    format: String,
) -> Result<String, String> {
    let entries = state.history.query(u32::MAX, 0)?;
    format_history_export(&entries, &format)
}

/// Render history entries for export. `json` is a pretty-printed array of the
/// full entries; `txt` is a human-readable log (refined text first, original
/// kept below it when it differs, error message for failed rows).
fn format_history_export(entries: &[TranscriptionEntry], format: &str) -> Result<String, String> {
    match format {
        "json" => serde_json::to_string_pretty(entries)
            .map_err(|e| format!("Failed to serialize history: {e}")),
        "txt" => {
            let blocks: Vec<String> = entries
                .iter()
                .map(|entry| {
                    let when = chrono::DateTime::from_timestamp(entry.timestamp, 0)
                        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                        .unwrap_or_else(|| entry.timestamp.to_string());
                    let mut block = format!(
                        "[{when}] {:?} · {} · {}\n{}",
                        entry.language,
                        entry.provider,
                        entry.status.as_str(),
                        entry.display_text(),
                    );
                    let refined_differs = entry
                        .refined_text
                        .as_deref()
                        .is_some_and(|refined| refined != entry.original_text);
                    if refined_differs {
                        block.push_str(&format!("\nOriginal: {}", entry.original_text));
                    }
                    if let Some(error) = entry.error_message.as_deref().filter(|e| !e.is_empty()) {
                        block.push_str(&format!("\nError: {error}"));
                    }
                    block
                })
                .collect();
            Ok(blocks.join("\n\n"))
        }
        other => Err(format!("Unsupported export format: {other}")),
    }
}

/// Search transcription history by text content.
#[tauri::command]
pub async fn search_history(
    state: tauri::State<'_, AppState>,
    query: String,
    limit: u32,
    offset: u32,
) -> Result<Vec<TranscriptionEntry>, String> {
    state.history.search(&query, limit, offset)
}

/// Delete a history entry by id.
#[tauri::command]
pub async fn delete_history_entry(
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    state.history.delete(&id)
}

/// Return the built-in refinement system prompt for a given language and tone.
///
/// Used by the frontend to show the default and to implement the "Reset" button.
#[tauri::command]
pub async fn get_default_refinement_prompt(language: Language, tone: TonePreset) -> String {
    prompts::for_language_and_tone(&language, &tone).to_string()
}

/// Get all dictionary entries.
#[tauri::command]
pub async fn get_dictionary_entries(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<DictionaryEntry>, String> {
    state.dictionary.get_all()
}

/// Get dictionary entry count.
#[tauri::command]
pub async fn get_dictionary_count(state: tauri::State<'_, AppState>) -> Result<usize, String> {
    state.dictionary.count()
}

/// Add a word to the dictionary.
#[tauri::command]
pub async fn add_dictionary_entry(
    state: tauri::State<'_, AppState>,
    word: String,
) -> Result<(), String> {
    state.dictionary.add(&word)
}

/// Delete a dictionary entry by id.
#[tauri::command]
pub async fn delete_dictionary_entry(
    state: tauri::State<'_, AppState>,
    id: i64,
) -> Result<(), String> {
    state.dictionary.delete(id)
}

/// List available audio input devices.
#[tauri::command]
pub async fn list_input_devices() -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(crate::audio::list_input_devices)
        .await
        .map_err(|e| format!("failed to list devices: {e}"))
}

/// Check for app updates by querying the GitHub releases API.
#[derive(Serialize)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
    pub update_available: bool,
    pub download_url: String,
}

#[tauri::command]
pub async fn check_for_update() -> Result<UpdateInfo, String> {
    let current = env!("CARGO_PKG_VERSION").to_string();
    let url = "https://api.github.com/repos/AkashiSN/voxpen-desktop/releases/latest";

    let client = reqwest::Client::builder()
        .user_agent("VoxPen-Desktop")
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let resp: serde_json::Value = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Network error: {e}"))?
        .json()
        .await
        .map_err(|e| format!("Parse error: {e}"))?;

    let tag = resp["tag_name"]
        .as_str()
        .ok_or("No tag_name in release")?
        .trim_start_matches('v')
        .to_string();

    let html_url = resp["html_url"]
        .as_str()
        .unwrap_or("https://github.com/AkashiSN/voxpen-desktop/releases")
        .to_string();

    let update_available = version_newer(&tag, &current);

    Ok(UpdateInfo {
        current,
        latest: tag,
        update_available,
        download_url: html_url,
    })
}

// ---------------------------------------------------------------------------
// Licensing IPC commands
// ---------------------------------------------------------------------------

/// Activate a license key and store the result.
#[tauri::command]
pub async fn activate_license(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    key: String,
) -> Result<LicenseInfo, String> {
    let info = state
        .license_manager
        .activate(&key)
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("usage-updated", ());
    let _ = app.emit("license-tier-changed", info.tier.clone());
    Ok(info)
}

/// Deactivate the current license and clear local storage.
#[tauri::command]
pub async fn deactivate_license(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state
        .license_manager
        .deactivate()
        .await
        .map_err(|e| e.to_string())?;
    let _ = app.emit("usage-updated", ());
    let _ = app.emit("license-tier-changed", LicenseTier::Free);
    Ok(())
}

/// Get the stored license information, if any.
#[tauri::command]
pub async fn get_license_info(
    state: tauri::State<'_, AppState>,
) -> Result<Option<LicenseInfo>, String> {
    Ok(state.license_manager.license_info())
}

/// Check usage access: piggyback verify + return per-category status.
#[tauri::command]
pub async fn get_usage_status(
    state: tauri::State<'_, AppState>,
) -> Result<CategorizedUsageStatus, String> {
    Ok(state.license_manager.check_access().await)
}

/// Get the current license tier (Free or Pro).
#[tauri::command]
pub async fn get_license_tier(state: tauri::State<'_, AppState>) -> Result<LicenseTier, String> {
    Ok(state.license_manager.current_tier())
}

// ---------------------------------------------------------------------------
// Audio file transcription (Pro feature)
// ---------------------------------------------------------------------------

/// Result of a file transcription.
#[derive(Debug, Clone, Serialize)]
pub struct FileTranscriptionResult {
    pub text: String,
    pub refined: Option<String>,
    pub srt: String,
    /// SRT with per-segment refined cue text (timestamps unchanged).
    /// Present when refinement is enabled and segment refine succeeds.
    pub refined_srt: Option<String>,
}

/// Supported audio MIME types for file transcription.
fn mime_for_extension(ext: &str) -> Option<&'static str> {
    match ext {
        "wav" => Some("audio/wav"),
        "mp3" => Some("audio/mpeg"),
        "flac" => Some("audio/flac"),
        "m4a" => Some("audio/mp4"),
        "ogg" | "oga" => Some("audio/ogg"),
        "webm" => Some("audio/webm"),
        _ => None,
    }
}

/// Transcribe an audio file.
///
/// Free users get 2/day; Pro users are unlimited.
/// Reads the file, validates format and size, sends to the STT API,
/// optionally refines with LLM, records usage, and saves to history.
#[tauri::command]
pub async fn transcribe_file(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    file_path: String,
) -> Result<FileTranscriptionResult, String> {
    use voxpen_core::api::groq::{self, ChatConfig, SttConfig};
    use voxpen_core::licensing::UsageStatus;
    use voxpen_core::pipeline::refine;

    // Check FileTranscription quota
    let file_status = state
        .license_manager
        .check_category(UsageCategory::FileTranscription);
    if file_status == UsageStatus::Exhausted {
        return Err(
            "Daily file transcription limit reached. Upgrade to Pro for unlimited access."
                .to_string(),
        );
    }

    // Validate file extension
    let path = std::path::Path::new(&file_path);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    let mime = mime_for_extension(&ext).ok_or_else(|| {
        format!("Unsupported format: .{ext}. Supported: wav, mp3, flac, m4a, ogg, webm")
    })?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("audio.wav")
        .to_string();

    // Read file
    let file_data = std::fs::read(&file_path).map_err(|e| format!("Failed to read file: {e}"))?;

    // Build STT config from settings
    let s = state.settings.lock().await;
    let stt_provider = s.stt_provider.clone();
    let api_key = crate::state::get_stt_api_key_from_handle(&app, &stt_provider)
        .map_err(|e| e.to_string())?;
    let config = SttConfig {
        api_key,
        model: s.stt_model.clone(),
        language: s.stt_language.clone(),
        response_format: "verbose_json".to_string(),
        prompt_override: None,
    };
    let refinement_enabled = s.refinement_enabled;
    let refinement_provider = s.refinement_provider.clone();
    let refinement_model = s.refinement_model.clone();
    let custom_prompt = s.refinement_prompt.clone();
    let tone_preset = s.tone_preset.clone();
    let custom_base_url = s.custom_base_url.clone();
    let stt_base_url = stt_base_url_for_settings(&s);
    let language = s.stt_language.clone();
    drop(s);

    // Transcribe: for WAV > 25MB use chunking, otherwise single-call
    let (text, segments) = if ext == "wav" && file_data.len() > 25 * 1024 * 1024 {
        use voxpen_core::audio::chunker::{chunk_wav, wav_duration_seconds};
        use voxpen_core::pipeline::chunked_transcribe::merge_segments;

        let chunks = chunk_wav(&file_data).map_err(|e| e.to_string())?;
        let mut chunk_results = Vec::new();

        for chunk in &chunks {
            let duration = wav_duration_seconds(chunk).map_err(|e| e.to_string())?;
            let verbose = groq::transcribe_file_with_segments_base_url(
                &config,
                chunk,
                "chunk.wav",
                "audio/wav",
                &stt_provider,
                &stt_base_url,
            )
            .await
            .map_err(|e| e.to_string())?;
            chunk_results.push((verbose, duration));
        }

        let merged = merge_segments(&chunk_results);
        (merged.text, merged.segments)
    } else if file_data.len() > 25 * 1024 * 1024 {
        return Err(format!(
            "File too large ({:.0} MB). Only PCM WAV files over 25 MB can be auto-chunked.\n\n\
             Convert with ffmpeg:\n\
             ffmpeg -i \"{}\" -ac 1 -ar 16000 -sample_fmt s16 output.wav",
            file_data.len() as f64 / (1024.0 * 1024.0),
            filename,
        ));
    } else {
        let verbose = groq::transcribe_file_with_segments_base_url(
            &config,
            &file_data,
            &filename,
            mime,
            &stt_provider,
            &stt_base_url,
        )
        .await
        .map_err(|e| e.to_string())?;
        (verbose.text, verbose.segments)
    };

    use voxpen_core::srt::format_srt;
    let srt_content = format_srt(&segments);

    // Optional LLM refinement:
    // - Full-text refine → polished TXT / UI refined field
    // - Per-segment refine → refined SRT (timestamps unchanged)
    let (refined, refined_srt) = if refinement_enabled {
        use voxpen_core::pipeline::segment_refine;

        let llm_key = crate::state::get_api_key_from_handle(&app, &refinement_provider)
            .map_err(|e| e.to_string())?;
        let chat_config = ChatConfig {
            api_key: llm_key,
            model: refinement_model,
            temperature: groq::LLM_TEMPERATURE,
            max_tokens: groq::LLM_MAX_TOKENS,
        };

        let refined = match refine::refine(
            &text,
            &chat_config,
            &language,
            &[],
            &custom_prompt,
            &tone_preset,
            &refinement_provider,
            &custom_base_url,
            None, // translation_target — wired in next task (TM-4)
        )
        .await
        {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!("refinement failed for file transcription: {e}");
                None
            }
        };

        let refined_srt = if segments.is_empty() {
            None
        } else {
            match segment_refine::refine_segments(
                &segments,
                &chat_config,
                &language,
                &[],
                &custom_prompt,
                &tone_preset,
                &refinement_provider,
                &custom_base_url,
                None,
            )
            .await
            {
                Ok(refined_segs) => Some(format_srt(&refined_segs)),
                Err(e) => {
                    eprintln!("segment refinement failed for file transcription: {e}");
                    None
                }
            }
        };

        (refined, refined_srt)
    } else {
        (None, None)
    };

    // Record per-category usage
    let _ = state
        .license_manager
        .record_usage(UsageCategory::FileTranscription);
    if refined.is_some() || refined_srt.is_some() {
        let _ = state
            .license_manager
            .record_usage(UsageCategory::Refinement);
    }
    let _ = app.emit("usage-updated", ());

    // Save to history
    let entry = voxpen_core::history::TranscriptionEntry {
        id: uuid::Uuid::new_v4().to_string(),
        timestamp: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64,
        original_text: text.clone(),
        refined_text: refined.clone(),
        language: language.clone(),
        audio_duration_ms: 0, // unknown for file uploads
        provider: stt_provider,
        status: TranscriptionStatus::Completed,
        error_message: None,
        audio_path: None,
        kind: voxpen_core::history::TranscriptionKind::Dictation,
        llm_provider: None,
        llm_model: None,
    };
    if let Err(e) = state.history.insert(&entry) {
        eprintln!("history insert error: {e}");
    }

    Ok(FileTranscriptionResult {
        text,
        refined,
        srt: srt_content,
        refined_srt,
    })
}

/// Retry a failed live transcription using its saved WAV and current settings.
#[tauri::command]
pub async fn retry_transcription(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<TranscriptionEntry, String> {
    use voxpen_core::api::groq::{self, ChatConfig, SttConfig};
    use voxpen_core::pipeline::refine;

    let entry = state
        .history
        .get(&id)?
        .ok_or_else(|| "history entry not found".to_string())?;
    if entry.status != TranscriptionStatus::Failed {
        return Err("only failed transcriptions can be retried".to_string());
    }
    let audio_path = entry
        .audio_path
        .as_deref()
        .ok_or_else(|| "failed entry has no saved audio path".to_string())?;
    let file_data = match crate::recording_store::read_recording(audio_path) {
        Ok(data) => data,
        Err(e) => {
            let _ = state.history.update_failed(&id, &entry.provider, &e);
            return Err(e);
        }
    };

    let s = state.settings.lock().await;
    let stt_provider = s.stt_provider.clone();
    let api_key = crate::state::get_stt_api_key_from_handle(&app, &stt_provider)
        .map_err(|e| e.to_string())?;
    let stt_config = SttConfig {
        api_key,
        model: s.stt_model.clone(),
        language: s.stt_language.clone(),
        response_format: "verbose_json".to_string(),
        prompt_override: None,
    };
    let refinement_enabled = s.refinement_enabled;
    let refinement_provider = s.refinement_provider.clone();
    let refinement_model = s.refinement_model.clone();
    let custom_prompt = s.refinement_prompt.clone();
    let tone_preset = s.tone_preset.clone();
    let custom_base_url = s.custom_base_url.clone();
    let stt_base_url = stt_base_url_for_settings(&s);
    let language = s.stt_language.clone();
    drop(s);

    let text =
        match transcribe_retry_wav(&stt_config, &file_data, &stt_provider, &stt_base_url).await {
            Ok(text) => text,
            Err(e) => {
                let message = e.to_string();
                let _ = state.history.update_failed(&id, &stt_provider, &message);
                return Err(message);
            }
        };

    let refined = if refinement_enabled {
        match crate::state::get_api_key_from_handle(&app, &refinement_provider) {
            Ok(llm_key) => {
                let chat_config = ChatConfig {
                    api_key: llm_key,
                    model: refinement_model,
                    temperature: groq::LLM_TEMPERATURE,
                    max_tokens: groq::LLM_MAX_TOKENS,
                };
                match refine::refine(
                    &text,
                    &chat_config,
                    &language,
                    &[],
                    &custom_prompt,
                    &tone_preset,
                    &refinement_provider,
                    &custom_base_url,
                    None,
                )
                .await
                {
                    Ok(r) => Some(r),
                    Err(e) => {
                        eprintln!("refinement failed for retry: {e}");
                        None
                    }
                }
            }
            Err(e) => {
                eprintln!("refinement skipped for retry: {e}");
                None
            }
        }
    } else {
        None
    };

    state.history.update_completed(
        &id,
        &text,
        refined.as_deref(),
        &language,
        entry.audio_duration_ms,
        &stt_provider,
    )?;
    // Retry succeeded: the saved audio has no further use.
    if let Err(e) = state.history.discard_recording(&id) {
        eprintln!("failed to discard retried recording: {e}");
    }

    state
        .history
        .get(&id)?
        .ok_or_else(|| "history entry missing after retry".to_string())
}

async fn transcribe_retry_wav(
    config: &voxpen_core::api::groq::SttConfig,
    file_data: &[u8],
    provider: &str,
    base_url: &str,
) -> Result<String, voxpen_core::error::AppError> {
    use voxpen_core::api::groq::transcribe_file_with_segments_base_url;

    if file_data.len() <= 25 * 1024 * 1024 {
        let verbose = transcribe_file_with_segments_base_url(
            config,
            file_data,
            "retry.wav",
            "audio/wav",
            provider,
            base_url,
        )
        .await?;
        return Ok(verbose.text);
    }

    let chunks = voxpen_core::audio::chunker::chunk_wav(file_data)?;
    let mut texts = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let verbose = transcribe_file_with_segments_base_url(
            config,
            &chunk,
            "retry.wav",
            "audio/wav",
            provider,
            base_url,
        )
        .await?;
        let text = verbose.text.trim();
        if !text.is_empty() {
            texts.push(text.to_string());
        }
    }
    Ok(texts.join(" "))
}

// ---------------------------------------------------------------------------
// File export helper
// ---------------------------------------------------------------------------

/// Write text content to a file path (for SRT/TXT export from the frontend).
#[tauri::command]
pub async fn write_text_file(file_path: String, content: String) -> Result<(), String> {
    std::fs::write(&file_path, content).map_err(|e| format!("Failed to write file: {e}"))
}

// ---------------------------------------------------------------------------
// Existing SRT refinement (no re-transcription)
// ---------------------------------------------------------------------------

/// Refine an existing SRT file: parse cues → per-segment LLM refine → new SRT.
///
/// Uses the Refinement usage quota (not FileTranscription). Always runs segment
/// refine regardless of the global refinement toggle — the user explicitly
/// requested this action. Timestamps are preserved.
#[tauri::command]
pub async fn refine_srt_file(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    file_path: String,
) -> Result<FileTranscriptionResult, String> {
    use voxpen_core::api::groq::{self, ChatConfig};
    use voxpen_core::licensing::UsageStatus;
    use voxpen_core::pipeline::segment_refine;
    use voxpen_core::srt::{format_srt, parse_srt, segments_to_text};

    // Check Refinement quota
    let refine_status = state
        .license_manager
        .check_category(UsageCategory::Refinement);
    if refine_status == UsageStatus::Exhausted {
        return Err(
            "Daily refinement limit reached. Upgrade to Pro for unlimited access.".to_string(),
        );
    }

    let path = std::path::Path::new(&file_path);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_default();
    if ext != "srt" {
        return Err(format!("Unsupported format: .{ext}. Expected a .srt file."));
    }

    let content = std::fs::read_to_string(&file_path)
        .map_err(|e| format!("Failed to read SRT file: {e}"))?;
    if content.len() > 5 * 1024 * 1024 {
        return Err("SRT file too large (max 5 MB).".to_string());
    }

    let segments = parse_srt(&content).map_err(|e| format!("Invalid SRT: {e}"))?;
    let srt_content = format_srt(&segments);
    let text = segments_to_text(&segments);

    let s = state.settings.lock().await;
    let refinement_provider = s.refinement_provider.clone();
    let refinement_model = s.refinement_model.clone();
    let custom_prompt = s.refinement_prompt.clone();
    let tone_preset = s.tone_preset.clone();
    let custom_base_url = s.custom_base_url.clone();
    let language = s.stt_language.clone();
    drop(s);

    let llm_key = crate::state::get_api_key_from_handle(&app, &refinement_provider)
        .map_err(|e| e.to_string())?;
    let chat_config = ChatConfig {
        api_key: llm_key,
        model: refinement_model,
        temperature: groq::LLM_TEMPERATURE,
        max_tokens: groq::LLM_MAX_TOKENS,
    };

    let refined_segments = segment_refine::refine_segments(
        &segments,
        &chat_config,
        &language,
        &[],
        &custom_prompt,
        &tone_preset,
        &refinement_provider,
        &custom_base_url,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;

    let refined_srt = format_srt(&refined_segments);
    let refined = segments_to_text(&refined_segments);

    let _ = state
        .license_manager
        .record_usage(UsageCategory::Refinement);
    let _ = app.emit("usage-updated", ());

    Ok(FileTranscriptionResult {
        text,
        refined: Some(refined),
        srt: srt_content,
        refined_srt: Some(refined_srt),
    })
}

// ---------------------------------------------------------------------------
// Local whisper model management IPC commands
// ---------------------------------------------------------------------------

/// List available local whisper models from the built-in catalog.
#[tauri::command]
pub async fn get_whisper_models() -> &'static [voxpen_core::whisper::models::WhisperModel] {
    voxpen_core::whisper::models::MODEL_CATALOG
}

/// Check the download / readiness status of a local whisper model.
#[tauri::command]
pub async fn get_model_status(
    state: tauri::State<'_, AppState>,
    model_id: String,
) -> Result<voxpen_core::whisper::models::ModelStatus, String> {
    let model = voxpen_core::whisper::models::model_by_id(&model_id)
        .ok_or_else(|| format!("unknown model: {model_id}"))?;
    Ok(voxpen_core::whisper::models::get_model_status(
        &state.models_dir,
        model,
    ))
}

/// Download a whisper model file with streaming progress events.
///
/// Emits `model-download-progress` events with `{ model_id, downloaded, total, progress }`
/// so the frontend can display a progress bar.
#[tauri::command]
pub async fn download_whisper_model(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    model_id: String,
) -> Result<(), String> {
    use tauri::Emitter;

    let model = voxpen_core::whisper::models::model_by_id(&model_id)
        .ok_or_else(|| format!("unknown model: {model_id}"))?;
    let models_dir = state.models_dir.clone();
    let model_id_for_cb = model_id.clone();

    voxpen_core::whisper::download::download_model(
        model.url,
        model.filename,
        &models_dir,
        move |downloaded, total| {
            let progress = if total > 0 {
                downloaded as f32 / total as f32
            } else {
                0.0
            };
            let _ = app.emit(
                "model-download-progress",
                serde_json::json!({
                    "model_id": model_id_for_cb,
                    "downloaded": downloaded,
                    "total": total,
                    "progress": progress,
                }),
            );
        },
    )
    .await
    .map_err(|e| e.to_string())?;

    Ok(())
}

/// Delete a downloaded whisper model file and any in-progress .part file.
#[tauri::command]
pub async fn delete_whisper_model(
    state: tauri::State<'_, AppState>,
    model_id: String,
) -> Result<(), String> {
    let model = voxpen_core::whisper::models::model_by_id(&model_id)
        .ok_or_else(|| format!("unknown model: {model_id}"))?;
    voxpen_core::whisper::models::delete_model(&state.models_dir, model).map_err(|e| e.to_string())
}

/// Simple semver comparison: is `latest` newer than `current`?
fn version_newer(latest: &str, current: &str) -> bool {
    let parse =
        |s: &str| -> Vec<u32> { s.split('.').filter_map(|p| p.parse::<u32>().ok()).collect() };
    let l = parse(latest);
    let c = parse(current);
    l > c
}

/// Returns the lowercase name of the currently active application.
/// Used by the Settings UI to help users discover what pattern to type.
/// Returns null if detection is unavailable (Wayland, macOS permissions, etc.).
#[tauri::command]
pub fn get_active_app_name() -> Option<String> {
    crate::active_window::get_active_app_name()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_return_correct_mime_for_supported_extensions() {
        assert_eq!(mime_for_extension("wav"), Some("audio/wav"));
        assert_eq!(mime_for_extension("mp3"), Some("audio/mpeg"));
        assert_eq!(mime_for_extension("flac"), Some("audio/flac"));
        assert_eq!(mime_for_extension("m4a"), Some("audio/mp4"));
        assert_eq!(mime_for_extension("ogg"), Some("audio/ogg"));
        assert_eq!(mime_for_extension("oga"), Some("audio/ogg"));
        assert_eq!(mime_for_extension("webm"), Some("audio/webm"));
    }

    #[test]
    fn should_return_none_for_unsupported_extensions() {
        assert_eq!(mime_for_extension("txt"), None);
        assert_eq!(mime_for_extension("pdf"), None);
        assert_eq!(mime_for_extension("mp4"), None);
        assert_eq!(mime_for_extension(""), None);
    }

    fn history_entry(
        id: &str,
        timestamp: i64,
        original: &str,
        refined: Option<&str>,
        status: TranscriptionStatus,
        error: Option<&str>,
    ) -> TranscriptionEntry {
        TranscriptionEntry {
            id: id.to_string(),
            timestamp,
            original_text: original.to_string(),
            refined_text: refined.map(str::to_string),
            language: Language::English,
            audio_duration_ms: 1200,
            provider: "groq".to_string(),
            status,
            error_message: error.map(str::to_string),
            audio_path: None,
            kind: voxpen_core::history::TranscriptionKind::Dictation,
            llm_provider: None,
            llm_model: None,
        }
    }

    #[test]
    fn should_export_history_as_json_array_roundtrip() {
        let entries = vec![
            history_entry(
                "a",
                1_700_000_000,
                "um hello",
                Some("Hello."),
                TranscriptionStatus::Completed,
                None,
            ),
            history_entry(
                "b",
                1_700_000_100,
                "broken",
                None,
                TranscriptionStatus::Failed,
                Some("HTTP 500"),
            ),
        ];

        let json = format_history_export(&entries, "json").unwrap();
        let parsed: Vec<TranscriptionEntry> = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed, entries);
    }

    #[test]
    fn should_export_history_as_plain_text_with_original_and_error() {
        let completed = TranscriptionStatus::Completed;
        let entries = vec![
            history_entry("a", 1_700_000_000, "um hello", Some("Hello."), completed.clone(), None),
            history_entry("b", 1_700_000_100, "same", Some("same"), completed, None),
            history_entry(
                "c",
                1_700_000_200,
                "lost audio",
                None,
                TranscriptionStatus::Failed,
                Some("HTTP 500"),
            ),
        ];

        let txt = format_history_export(&entries, "txt").unwrap();

        assert_eq!(
            txt,
            "[2023-11-14 22:13:20 UTC] English · groq · completed\nHello.\nOriginal: um hello\n\n\
             [2023-11-14 22:15:00 UTC] English · groq · completed\nsame\n\n\
             [2023-11-14 22:16:40 UTC] English · groq · failed\nlost audio\nError: HTTP 500"
        );
    }

    #[test]
    fn should_export_empty_history_and_reject_unknown_format() {
        assert_eq!(format_history_export(&[], "json").unwrap(), "[]");
        assert_eq!(format_history_export(&[], "txt").unwrap(), "");
        assert!(format_history_export(&[], "csv").is_err());
    }

    #[test]
    fn should_compare_versions_correctly() {
        assert!(version_newer("1.1.0", "1.0.0"));
        assert!(version_newer("2.0.0", "1.9.9"));
        assert!(!version_newer("1.0.0", "1.0.0"));
        assert!(!version_newer("0.9.0", "1.0.0"));
    }
}
