use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread;

use tauri::AppHandle;
use tauri::Emitter;
use tauri::Manager;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, ShortcutState};

use voxpen_core::audio::recorder::AudioRecorder;
use voxpen_core::pipeline::settings::find_matching_tone;
use voxpen_core::pipeline::state::{PipelineState, RecordingMode};

use crate::state::AppState;

const SINGLE_KEY_RELEASE_DEBOUNCE_MS: u64 = 50;

/// Lookup table mapping index (1-based) to rdev::Key.
/// Index 0 means "disabled / no key active".
const RDEV_KEY_TABLE: &[rdev::Key] = &[
    rdev::Key::AltGr,        // 1  — RAlt
    rdev::Key::Alt,          // 2  — LAlt
    rdev::Key::ControlRight, // 3  — RControl
    rdev::Key::ControlLeft,  // 4  — LControl
    rdev::Key::ShiftRight,   // 5  — RShift
    rdev::Key::ShiftLeft,    // 6  — LShift
    rdev::Key::F1,           // 7
    rdev::Key::F2,           // 8
    rdev::Key::F3,           // 9
    rdev::Key::F4,           // 10
    rdev::Key::F5,           // 11
    rdev::Key::F6,           // 12
    rdev::Key::F7,           // 13
    rdev::Key::F8,           // 14
    rdev::Key::F9,           // 15
    rdev::Key::F10,          // 16
    rdev::Key::F11,          // 17
    rdev::Key::F12,          // 18
];

/// Shared state for the persistent rdev listener thread.
struct RdevState {
    /// 1-based index into RDEV_KEY_TABLE for PTT key. 0 = disabled.
    ptt_key_index: AtomicU8,
    /// 1-based index into RDEV_KEY_TABLE for Toggle key. 0 = disabled.
    toggle_key_index: AtomicU8,
    /// Whether the listener thread has already been spawned.
    thread_spawned: AtomicBool,
    /// Debounce flag shared with the hotkey event handler.
    processing: Arc<AtomicBool>,
}

/// Tracks a single rdev key across key-repeat press/release pairs.
///
/// Some Linux input stacks report held keys as repeated Release/Press pairs.
/// For push-to-talk that would stop the recording at the first repeat tick.
/// We defer Release briefly and cancel it if a matching Press arrives.
struct SingleKeyState {
    down: AtomicBool,
    release_pending: AtomicBool,
}

impl SingleKeyState {
    fn new() -> Self {
        Self {
            down: AtomicBool::new(false),
            release_pending: AtomicBool::new(false),
        }
    }

    fn on_press(&self) -> bool {
        if self.release_pending.swap(false, Ordering::SeqCst) {
            self.down.store(true, Ordering::SeqCst);
            return false;
        }

        !self.down.swap(true, Ordering::SeqCst)
    }

    fn on_release(&self) -> bool {
        if self.down.swap(false, Ordering::SeqCst) {
            self.release_pending.store(true, Ordering::SeqCst);
            true
        } else {
            false
        }
    }

    fn should_emit_debounced_release(&self) -> bool {
        self.release_pending.swap(false, Ordering::SeqCst) && !self.down.load(Ordering::SeqCst)
    }

    fn reset(&self) {
        self.down.store(false, Ordering::SeqCst);
        self.release_pending.store(false, Ordering::SeqCst);
    }
}

/// Tracks one recording attempt so a key Release can only stop the Press
/// that started it.
///
/// Before this existed, every Release spawned a stop task that waited up to
/// 3 s for recording to begin. A Release with no matching Press (the press
/// was ignored while the previous transcription was still processing, or a
/// key event went missing) would then stop the *next* recording a few
/// milliseconds after it started. The user's real Release re-armed the trap,
/// so every retry failed with "Recording was too short".
pub struct RecordingSignal {
    /// A press was accepted and the async start task is in flight.
    start_pending: AtomicBool,
    /// The recorder is running and nobody has claimed the stop yet.
    recording: AtomicBool,
}

/// Outcome of a stop task polling [`RecordingSignal::poll_stop`].
#[derive(Debug, PartialEq, Eq)]
pub enum StopPoll {
    /// Recording was active and this caller now owns stopping it.
    Ready,
    /// A start task is still in flight; poll again shortly.
    Pending,
    /// Nothing is recording and no start is pending: drop the stop request.
    Abandon,
}

impl RecordingSignal {
    pub fn new() -> Self {
        Self {
            start_pending: AtomicBool::new(false),
            recording: AtomicBool::new(false),
        }
    }

    /// A press was accepted: the async start task is now in flight.
    pub fn begin_start(&self) {
        self.recording.store(false, Ordering::SeqCst);
        self.start_pending.store(true, Ordering::SeqCst);
    }

    /// The recorder started successfully. Sets `recording` before clearing
    /// `start_pending` so a concurrent `poll_stop` never sees both false.
    pub fn mark_started(&self) {
        self.recording.store(true, Ordering::SeqCst);
        self.start_pending.store(false, Ordering::SeqCst);
    }

    /// The start task bailed out before the recorder started.
    pub fn mark_start_failed(&self) {
        self.start_pending.store(false, Ordering::SeqCst);
        self.recording.store(false, Ordering::SeqCst);
    }

    pub fn is_recording(&self) -> bool {
        self.recording.load(Ordering::SeqCst)
    }

    /// Release handler: is there anything for a stop task to wait for?
    pub fn has_active_attempt(&self) -> bool {
        self.recording.load(Ordering::SeqCst) || self.start_pending.load(Ordering::SeqCst)
    }

    /// Stop task: try to claim the active recording.
    pub fn poll_stop(&self) -> StopPoll {
        // Read `start_pending` before swapping `recording`: `mark_started`
        // writes them in the opposite order, so the two can never both read
        // false while a start is actually completing.
        let pending = self.start_pending.load(Ordering::SeqCst);
        if self.recording.swap(false, Ordering::SeqCst) {
            StopPoll::Ready
        } else if pending {
            StopPoll::Pending
        } else {
            StopPoll::Abandon
        }
    }
}

impl Default for RecordingSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Look up a key name and return its 1-based index into RDEV_KEY_TABLE.
fn rdev_key_index(name: &str) -> Option<u8> {
    let key = parse_rdev_key(name)?;
    RDEV_KEY_TABLE
        .iter()
        .position(|k| *k == key)
        .map(|i| (i + 1) as u8)
}

/// Tracks active hotkey registrations for PTT, Toggle, and Voice Edit modes.
pub struct HotkeyManager {
    registered_ptt: Option<String>,
    registered_toggle: Option<String>,
    registered_edit: Option<String>,
    registered_listen_command: Option<String>,
    rdev_state: Arc<RdevState>,
}

impl HotkeyManager {
    pub fn new() -> Self {
        Self {
            registered_ptt: None,
            registered_toggle: None,
            registered_edit: None,
            registered_listen_command: None,
            rdev_state: Arc::new(RdevState {
                ptt_key_index: AtomicU8::new(0),
                toggle_key_index: AtomicU8::new(0),
                thread_spawned: AtomicBool::new(false),
                processing: Arc::new(AtomicBool::new(false)),
            }),
        }
    }

    /// Register PTT, Toggle, and Voice Edit hotkeys. Any can be empty to skip.
    ///
    /// Individual registration failures are collected but do not prevent other
    /// hotkeys from being registered.  The rdev listener thread is always
    /// started so that single-key shortcuts keep working even when X11 combo
    /// grabs fail (e.g. after a KDE/XWayland upgrade).
    pub fn register_all(
        &mut self,
        app: &AppHandle,
        ptt_shortcut: &str,
        toggle_shortcut: &str,
        edit_shortcut: &str,
        listen_command_enabled: bool,
        listen_command_shortcut: &str,
    ) -> Result<(), String> {
        self.unregister_all(app);

        let mut errors: Vec<String> = Vec::new();

        if !ptt_shortcut.is_empty() {
            let res = if is_combo_shortcut(ptt_shortcut) {
                self.register_combo(app, ptt_shortcut, RecordingMode::HoldToRecord)
            } else {
                self.register_single_key(ptt_shortcut, RecordingMode::HoldToRecord)
            };
            match res {
                Ok(()) => self.registered_ptt = Some(ptt_shortcut.to_string()),
                Err(e) => errors.push(e),
            }
        }

        if !toggle_shortcut.is_empty() {
            let res = if is_combo_shortcut(toggle_shortcut) {
                self.register_combo(app, toggle_shortcut, RecordingMode::Toggle)
            } else {
                self.register_single_key(toggle_shortcut, RecordingMode::Toggle)
            };
            match res {
                Ok(()) => self.registered_toggle = Some(toggle_shortcut.to_string()),
                Err(e) => errors.push(e),
            }
        }

        // Register Voice Edit hotkey (combo only; single-key support deferred)
        if !edit_shortcut.is_empty() && is_combo_shortcut(edit_shortcut) {
            match self.register_edit_combo(app, edit_shortcut) {
                Ok(()) => self.registered_edit = Some(edit_shortcut.to_string()),
                Err(e) => errors.push(e),
            }
        }

        if listen_command_enabled
            && !listen_command_shortcut.is_empty()
            && is_combo_shortcut(listen_command_shortcut)
        {
            match self.register_listen_command_combo(app, listen_command_shortcut) {
                Ok(()) => {
                    self.registered_listen_command = Some(listen_command_shortcut.to_string())
                }
                Err(e) => errors.push(e),
            }
        } else if listen_command_enabled && !listen_command_shortcut.is_empty() {
            errors.push("Listen command shortcut must be a key combination".to_string());
        }

        // Always start the rdev listener so single-key shortcuts work even
        // when X11 combo registration fails.
        self.ensure_rdev_thread(app);

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn unregister_all(&mut self, app: &AppHandle) {
        // Always clear X11 grabs unconditionally — stale grabs from a previous
        // crash or from a failed partial registration must be cleaned up.
        let _ = app.global_shortcut().unregister_all();
        self.rdev_state.ptt_key_index.store(0, Ordering::SeqCst);
        self.rdev_state.toggle_key_index.store(0, Ordering::SeqCst);
        self.registered_ptt = None;
        self.registered_toggle = None;
        self.registered_edit = None;
        self.registered_listen_command = None;
    }

    fn register_listen_command_combo(&self, app: &AppHandle, shortcut: &str) -> Result<(), String> {
        let app_handle = app.clone();
        let processing = self.rdev_state.processing.clone();

        app.global_shortcut()
            .on_shortcut(shortcut, move |_app, _shortcut, event| {
                let app = app_handle.clone();
                let state: tauri::State<'_, AppState> = app.state();
                handle_listen_command_hotkey_event(&app, &state, event.state, &processing, true);
            })
            .map_err(|e| {
                format!(
                    "Failed to register listen command shortcut '{}': {}",
                    shortcut, e
                )
            })?;

        Ok(())
    }

    fn register_edit_combo(&self, app: &AppHandle, shortcut: &str) -> Result<(), String> {
        let app_handle = app.clone();
        let processing = self.rdev_state.processing.clone();

        app.global_shortcut()
            .on_shortcut(shortcut, move |_app, _shortcut, event| {
                let app = app_handle.clone();
                let state: tauri::State<'_, AppState> = app.state();
                handle_edit_hotkey_event(&app, &state, event.state, &processing, true);
            })
            .map_err(|e| format!("Failed to register edit shortcut '{}': {}", shortcut, e))?;

        Ok(())
    }

    fn register_combo(
        &self,
        app: &AppHandle,
        shortcut: &str,
        mode: RecordingMode,
    ) -> Result<(), String> {
        let app_handle = app.clone();
        let processing = self.rdev_state.processing.clone();

        app.global_shortcut()
            .on_shortcut(shortcut, move |_app, _shortcut, event| {
                let app = app_handle.clone();
                let state: tauri::State<'_, AppState> = app.state();
                handle_hotkey_event(&app, &state, event.state, &processing, true, &mode);
            })
            .map_err(|e| format!("Failed to register shortcut '{}': {}", shortcut, e))?;

        Ok(())
    }

    fn register_single_key(&self, key_name: &str, mode: RecordingMode) -> Result<(), String> {
        let index = rdev_key_index(key_name).ok_or_else(|| format!("Unknown key: {}", key_name))?;

        match mode {
            RecordingMode::HoldToRecord => {
                self.rdev_state.ptt_key_index.store(index, Ordering::SeqCst);
            }
            RecordingMode::Toggle => {
                self.rdev_state
                    .toggle_key_index
                    .store(index, Ordering::SeqCst);
            }
        }

        // Reset processing flag so a fresh registration starts clean
        self.rdev_state.processing.store(false, Ordering::SeqCst);

        Ok(())
    }

    /// Ensure the persistent rdev listener thread is running.
    fn ensure_rdev_thread(&self, app: &AppHandle) {
        if self
            .rdev_state
            .thread_spawned
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            let app_handle = app.clone();
            let rdev_state = self.rdev_state.clone();

            thread::spawn(move || {
                let ptt_state = Arc::new(SingleKeyState::new());
                let toggle_state = Arc::new(SingleKeyState::new());

                if let Err(e) = rdev::listen(move |event| {
                    let ptt_idx = rdev_state.ptt_key_index.load(Ordering::SeqCst);
                    let toggle_idx = rdev_state.toggle_key_index.load(Ordering::SeqCst);

                    match event.event_type {
                        rdev::EventType::KeyPress(k) => {
                            // Check PTT key
                            if ptt_idx > 0
                                && k == RDEV_KEY_TABLE[(ptt_idx - 1) as usize]
                                && ptt_state.on_press()
                            {
                                let app = app_handle.clone();
                                let s: tauri::State<'_, AppState> = app.state();
                                handle_hotkey_event(
                                    &app,
                                    &s,
                                    ShortcutState::Pressed,
                                    &rdev_state.processing,
                                    false,
                                    &RecordingMode::HoldToRecord,
                                );
                            }
                            // Check Toggle key
                            if toggle_idx > 0
                                && k == RDEV_KEY_TABLE[(toggle_idx - 1) as usize]
                                && toggle_state.on_press()
                            {
                                let app = app_handle.clone();
                                let s: tauri::State<'_, AppState> = app.state();
                                handle_hotkey_event(
                                    &app,
                                    &s,
                                    ShortcutState::Pressed,
                                    &rdev_state.processing,
                                    false,
                                    &RecordingMode::Toggle,
                                );
                            }
                        }
                        rdev::EventType::KeyRelease(k) => {
                            // Check PTT key
                            if ptt_idx > 0
                                && k == RDEV_KEY_TABLE[(ptt_idx - 1) as usize]
                                && ptt_state.on_release()
                            {
                                schedule_single_key_release(
                                    app_handle.clone(),
                                    rdev_state.clone(),
                                    ptt_state.clone(),
                                    RecordingMode::HoldToRecord,
                                );
                            }
                            // Check Toggle key
                            if toggle_idx > 0
                                && k == RDEV_KEY_TABLE[(toggle_idx - 1) as usize]
                                && toggle_state.on_release()
                            {
                                schedule_single_key_release(
                                    app_handle.clone(),
                                    rdev_state.clone(),
                                    toggle_state.clone(),
                                    RecordingMode::Toggle,
                                );
                            }
                        }
                        _ => {}
                    }

                    // Reset key_down flags when respective key is disabled
                    if ptt_idx == 0 {
                        ptt_state.reset();
                    }
                    if toggle_idx == 0 {
                        toggle_state.reset();
                    }
                }) {
                    eprintln!("rdev: listen failed: {e:?}");
                }
            });
        }
    }
}

fn schedule_single_key_release(
    app_handle: AppHandle,
    rdev_state: Arc<RdevState>,
    key_state: Arc<SingleKeyState>,
    mode: RecordingMode,
) {
    thread::spawn(move || {
        thread::sleep(std::time::Duration::from_millis(
            SINGLE_KEY_RELEASE_DEBOUNCE_MS,
        ));

        if key_state.should_emit_debounced_release() {
            let app = app_handle.clone();
            let s: tauri::State<'_, AppState> = app.state();
            handle_hotkey_event(
                &app,
                &s,
                ShortcutState::Released,
                &rdev_state.processing,
                false,
                &mode,
            );
        }
    });
}

/// Returns true if shortcut string is a combo (contains '+').
pub(crate) fn is_combo_shortcut(s: &str) -> bool {
    s.contains('+')
}

/// Map a single-key name to an rdev::Key.
fn parse_rdev_key(name: &str) -> Option<rdev::Key> {
    match name {
        "RAlt" => Some(rdev::Key::AltGr),
        "LAlt" => Some(rdev::Key::Alt),
        "RControl" => Some(rdev::Key::ControlRight),
        "LControl" => Some(rdev::Key::ControlLeft),
        "RShift" => Some(rdev::Key::ShiftRight),
        "LShift" => Some(rdev::Key::ShiftLeft),
        "F1" => Some(rdev::Key::F1),
        "F2" => Some(rdev::Key::F2),
        "F3" => Some(rdev::Key::F3),
        "F4" => Some(rdev::Key::F4),
        "F5" => Some(rdev::Key::F5),
        "F6" => Some(rdev::Key::F6),
        "F7" => Some(rdev::Key::F7),
        "F8" => Some(rdev::Key::F8),
        "F9" => Some(rdev::Key::F9),
        "F10" => Some(rdev::Key::F10),
        "F11" => Some(rdev::Key::F11),
        "F12" => Some(rdev::Key::F12),
        _ => None,
    }
}

/// Resolved action after considering recording mode and platform quirks.
#[derive(Debug, PartialEq, Eq)]
enum HotkeyAction {
    Start,
    Stop,
    Ignore,
}

/// Determine what action to take given the raw shortcut state, the current
/// recording mode, and whether we are currently recording.
///
/// Platform note: on Windows, `tauri-plugin-global-shortcut` combo keys use
/// `RegisterHotKey` which **only fires Pressed** — Released never arrives.
/// Single keys via rdev get real Press/Release events on all platforms.
/// We therefore treat combo keys on Windows the same as Toggle: every Press
/// toggles between Start and Stop.
fn resolve_action(
    shortcut_state: ShortcutState,
    mode: &RecordingMode,
    is_recording: bool,
    is_combo: bool,
) -> HotkeyAction {
    // On Windows, combo shortcuts only fire Pressed — we must toggle on Press
    // regardless of the user's recording mode setting.
    let force_toggle = cfg!(target_os = "windows") && is_combo;

    match mode {
        RecordingMode::Toggle => {
            // Toggle: only act on Press events — ignore Release entirely.
            if shortcut_state == ShortcutState::Pressed {
                if is_recording {
                    HotkeyAction::Stop
                } else {
                    HotkeyAction::Start
                }
            } else {
                HotkeyAction::Ignore
            }
        }
        RecordingMode::HoldToRecord => {
            if force_toggle {
                // Windows combo: emulate hold-to-record as toggle since
                // Release events never arrive.
                if shortcut_state == ShortcutState::Pressed {
                    if is_recording {
                        HotkeyAction::Stop
                    } else {
                        HotkeyAction::Start
                    }
                } else {
                    HotkeyAction::Ignore
                }
            } else {
                // Normal hold: Press=Start, Release=Stop
                match shortcut_state {
                    ShortcutState::Pressed => HotkeyAction::Start,
                    ShortcutState::Released => HotkeyAction::Stop,
                }
            }
        }
    }
}

/// Shared stop logic called by both manual key release and the auto-timeout task.
///
/// `pcm_data` must already be captured from the recorder before calling this.
#[allow(clippy::too_many_arguments, unused_variables)]
async fn do_stop_recording(
    app: tauri::AppHandle,
    controller: Arc<
        tokio::sync::Mutex<
            voxpen_core::pipeline::controller::PipelineController<
                crate::state::GroqSttProvider,
                crate::state::GroqLlmProvider,
            >,
        >,
    >,
    clipboard: Arc<dyn voxpen_core::input::clipboard::ClipboardManager>,
    keyboard: Arc<dyn voxpen_core::input::paste::KeySimulator>,
    settings: Arc<tokio::sync::Mutex<voxpen_core::pipeline::settings::Settings>>,
    history: Arc<crate::history::HistoryDb>,
    dictionary: Arc<crate::dictionary::DictionaryDb>,
    license_mgr: Arc<
        voxpen_core::licensing::LicenseManager<
            voxpen_core::licensing::DirectLemonSqueezy,
            crate::licensing::TauriLicenseStore,
            crate::licensing::SqliteUsageDb,
        >,
    >,
    pcm_data: Vec<i16>,
    processing_flag: Arc<std::sync::atomic::AtomicBool>,
    focused_window_id: Option<String>,
    active_app: Option<String>,
) {
    use std::sync::atomic::Ordering;
    use tauri::Emitter;
    use voxpen_core::history::TranscriptionStatus;
    #[cfg(not(target_os = "linux"))]
    use voxpen_core::input::paste::paste_text;
    use voxpen_core::pipeline::state::PipelineState;

    let pcm_len = pcm_data.len();

    // Reject very short recordings (<0.25s at 16kHz) with visible feedback.
    if pcm_len < 4000 {
        let message = "Recording was too short. Speak for at least 0.25 seconds.".to_string();
        let ctrl = controller.lock().await;
        ctrl.emit_error(message);
        drop(ctrl);
        processing_flag.store(false, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        // Only clear the error overlay if nothing new started meanwhile.
        // Resetting unconditionally wiped a recording the user began within
        // these 2 s: the overlay vanished and the stop was then rejected as
        // "not currently recording".
        let ctrl = controller.lock().await;
        if matches!(ctrl.current_state(), PipelineState::Error { .. }) {
            ctrl.reset();
        }
        return;
    }

    // Reject silent recordings — prevents Whisper hallucinations when
    // the user presses the hotkey but doesn't speak.
    if voxpen_core::audio::is_silent(&pcm_data) {
        let message = "No speech detected. Please try again.".to_string();
        let ctrl = controller.lock().await;
        ctrl.emit_error(message);
        drop(ctrl);
        processing_flag.store(false, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        // Only clear the error overlay if nothing new started meanwhile.
        // Resetting unconditionally wiped a recording the user began within
        // these 2 s: the overlay vanished and the stop was then rejected as
        // "not currently recording".
        let ctrl = controller.lock().await;
        if matches!(ctrl.current_state(), PipelineState::Error { .. }) {
            ctrl.reset();
        }
        return;
    }

    let entry_id = uuid::Uuid::new_v4().to_string();
    let audio_path = match crate::recording_store::save_live_recording(&app, &entry_id, &pcm_data) {
        Ok(path) => Some(path),
        Err(e) => {
            eprintln!("failed to save retryable recording: {e}");
            None
        }
    };

    // Fetch vocabulary for prompt injection
    let vocab_words = dictionary.get_words(500).unwrap_or_default();
    let stt_lang = {
        let s = settings.lock().await;
        s.stt_language.clone()
    };
    let vocabulary_hint =
        voxpen_core::pipeline::vocabulary::build_stt_hint(&vocab_words, &stt_lang);

    // Run pipeline: STT + optional LLM refinement
    let ctrl = controller.lock().await;
    let result = ctrl
        .on_stop_recording(pcm_data, vocabulary_hint, vocab_words)
        .await;
    let final_state = ctrl.current_state();
    drop(ctrl);

    // Save to history and auto-paste result
    if let Ok(final_text) = &result {
        let (original, refined) = match &final_state {
            PipelineState::Refined { original, refined } => {
                (original.clone(), Some(refined.clone()))
            }
            _ => (final_text.clone(), None),
        };
        let has_refined = refined.is_some();

        let s = settings.lock().await;
        let entry = voxpen_core::history::TranscriptionEntry {
            id: entry_id.clone(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            original_text: original,
            refined_text: refined,
            language: s.stt_language.clone(),
            audio_duration_ms: (pcm_len as u64 * 1000) / 16000,
            provider: s.stt_provider.clone(),
            status: TranscriptionStatus::Completed,
            error_message: None,
            audio_path: audio_path.clone(),
            kind: voxpen_core::history::TranscriptionKind::Dictation,
            llm_provider: None,
            llm_model: None,
        };
        let auto_paste = s.auto_paste;
        drop(s);

        if let Err(e) = history.insert(&entry) {
            eprintln!("history insert error: {e}");
        }

        // Record per-category usage for licensing and update tray
        let _ = license_mgr.record_usage(voxpen_core::licensing::UsageCategory::VoiceInput);
        if has_refined {
            let _ = license_mgr.record_usage(voxpen_core::licensing::UsageCategory::Refinement);
        }
        let _ = app.emit("usage-updated", ());

        if auto_paste {
            // Hide the overlay BEFORE pasting. On KDE Wayland, a visible
            // overlay window (even with focusable=false) blocks uinput key
            // events from reaching the user's focused app.
            {
                let ctrl = controller.lock().await;
                ctrl.reset();
                drop(ctrl);
            }
            // Give the compositor time to process the overlay hide.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;

            #[cfg(target_os = "linux")]
            {
                let original = clipboard.get_text().unwrap_or(None);
                let script_path = crate::paste_script_path(&app);
                let mut cmd = std::process::Command::new("setsid");
                cmd.arg(&script_path).arg(final_text);
                if let Some(ref orig) = original {
                    cmd.arg(orig);
                }
                if let Some(ref wid) = focused_window_id {
                    cmd.env("VOXPEN_WINDOW_ID", wid);
                }
                if let Some(ref app_name) = active_app {
                    cmd.env("VOXPEN_ACTIVE_APP", app_name.to_lowercase());
                }
                match cmd
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::inherit())
                    .spawn()
                {
                    Ok(mut child) => {
                        // Wait briefly for the paste script to finish so we can log errors
                        match child.wait() {
                            Ok(status) => {
                                if !status.success() {
                                    eprintln!("paste: script exited with {status}");
                                }
                            }
                            Err(e) => eprintln!("paste: wait error: {e}"),
                        }
                    }
                    Err(e) => eprintln!("paste: script spawn failed: {e}"),
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                let text = final_text.clone();
                let cb = clipboard.clone();
                let kb = keyboard.clone();
                match tokio::task::spawn_blocking(move || {
                    paste_text(cb.as_ref(), kb.as_ref(), &text)
                })
                .await
                {
                    Ok(Err(e)) => eprintln!("paste failed: {e}"),
                    Err(e) => eprintln!("paste panicked: {e}"),
                    Ok(Ok(())) => {}
                }
            }
        }
    } else if let Err(ref e) = result {
        eprintln!("pipeline error: {e}");
        let s = settings.lock().await;
        let entry = voxpen_core::history::TranscriptionEntry {
            id: entry_id,
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            original_text: String::new(),
            refined_text: None,
            language: s.stt_language.clone(),
            audio_duration_ms: (pcm_len as u64 * 1000) / 16000,
            provider: s.stt_provider.clone(),
            status: TranscriptionStatus::Failed,
            error_message: Some(e.to_string()),
            audio_path,
            kind: voxpen_core::history::TranscriptionKind::Dictation,
            llm_provider: None,
            llm_model: None,
        };
        drop(s);
        if let Err(history_error) = history.insert(&entry) {
            eprintln!("history insert error for failed transcription: {history_error}");
        }
    }

    // Allow next hotkey press immediately after paste completes.
    processing_flag.store(false, Ordering::SeqCst);

    // Reset to idle after delay (cosmetic — clears overlay)
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let ctrl = controller.lock().await;
    match ctrl.current_state() {
        PipelineState::Result { .. }
        | PipelineState::Refined { .. }
        | PipelineState::Error { .. } => {
            ctrl.reset();
        }
        _ => {}
    }
    drop(ctrl);
}

/// Shared press/release handler used by both combo and single-key backends.
/// The recording `mode` is determined by which hotkey was pressed (PTT vs Toggle).
fn handle_hotkey_event(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    shortcut_state: ShortcutState,
    processing: &Arc<AtomicBool>,
    is_combo: bool,
    mode: &RecordingMode,
) {
    let is_recording = state.recording_signal.is_recording();
    let action = resolve_action(shortcut_state, mode, is_recording, is_combo);

    match action {
        HotkeyAction::Ignore => {}
        HotkeyAction::Start => {
            if processing
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }

            // Capture active app and window ID BEFORE spawning (sync context = most accurate timing).
            // The window ID is needed on Linux to restore focus before auto-paste,
            // since KDE Wayland does not return keyboard focus after a global shortcut.
            let active_app = crate::active_window::get_active_app_name();
            #[cfg(target_os = "linux")]
            let focused_window_id = crate::active_window::get_focused_window_id();
            #[cfg(not(target_os = "linux"))]
            let focused_window_id: Option<String> = None;
            let controller = state.controller.clone();
            let recorder = state.recorder.clone();
            let recording_signal = state.recording_signal.clone();
            let settings = state.settings.clone();
            let license_mgr = state.license_manager.clone();
            let app_for_err = app.clone();
            let processing_flag = processing.clone();
            let clipboard = state.clipboard.clone();
            let keyboard = state.keyboard.clone();
            let history = state.history.clone();
            let dictionary = state.dictionary.clone();
            let timeout_handle = state.recording_timeout_handle.clone();
            let auto_tone_override = state.auto_tone_override.clone();
            let audio_ducker = state.audio_ducker.clone();

            // Mark a start as in flight so the matching Release can wait for it.
            recording_signal.begin_start();

            tauri::async_runtime::spawn(async move {
                // License usage gate — check VoiceInput category specifically
                let voice_status =
                    license_mgr.check_category(voxpen_core::licensing::UsageCategory::VoiceInput);
                match &voice_status {
                    voxpen_core::licensing::UsageStatus::Exhausted => {
                        let _ = app_for_err.emit("usage-exhausted", ());
                        recording_signal.mark_start_failed();
                        processing_flag.store(false, Ordering::SeqCst);
                        return;
                    }
                    voxpen_core::licensing::UsageStatus::Warning { remaining } => {
                        let _ = app_for_err.emit("usage-warning", remaining);
                    }
                    _ => {}
                }

                // Promo expiration notification — one-time per app session
                if let Some(info) = license_mgr.license_info() {
                    if let Some(exp) = info.expires_at {
                        if chrono::Utc::now().timestamp() >= exp {
                            use std::sync::atomic::AtomicBool;
                            static PROMO_EXPIRED_EMITTED: AtomicBool = AtomicBool::new(false);
                            if !PROMO_EXPIRED_EMITTED.swap(true, Ordering::SeqCst) {
                                let _ = app_for_err.emit("promo-expired", ());
                            }
                        }
                    }
                }

                // Set preferred microphone device before starting
                let mic_device = {
                    let s = settings.lock().await;
                    s.microphone_device.clone()
                };
                recorder.set_preferred_device(mic_device);

                // Apply auto-tone rule for this session if a rule matches.
                if let Some(ref app_name) = active_app {
                    let s = settings.lock().await;
                    if let Some(tone) = find_matching_tone(&s.app_tone_rules, app_name) {
                        *auto_tone_override.lock().await = Some(tone);
                    }
                    drop(s);
                }

                let ctrl = controller.lock().await;
                if let Err(e) = ctrl.on_start_recording() {
                    let _ = app_for_err.emit(
                        "pipeline-state",
                        &PipelineState::Error {
                            message: e.to_string(),
                        },
                    );
                    recording_signal.mark_start_failed();
                    processing_flag.store(false, Ordering::SeqCst);
                    return;
                }
                drop(ctrl);
                match recorder.start() {
                    Ok(()) => {
                        // Duck other apps' audio BEFORE announcing the recording.
                        // The stop task restores volumes as soon as it sees the
                        // recording; if duck() ran after that, the lowered volume
                        // would never be put back.
                        {
                            let s = settings.lock().await;
                            if s.audio_ducking_enabled {
                                if let Err(e) = audio_ducker.duck(s.audio_ducking_volume) {
                                    eprintln!("audio ducking failed (non-fatal): {e}");
                                }
                            }
                        }

                        // Signal that recording has actually started
                        recording_signal.mark_started();

                        // Read max duration setting
                        let max_secs = {
                            let s = settings.lock().await;
                            s.max_recording_secs
                        };

                        if max_secs > 0 {
                            let timeout_controller = controller.clone();
                            let timeout_recorder = recorder.clone();
                            let timeout_clipboard = clipboard.clone();
                            let timeout_keyboard = keyboard.clone();
                            let timeout_settings = settings.clone();
                            let timeout_history = history.clone();
                            let timeout_dictionary = dictionary.clone();
                            let timeout_license_mgr = license_mgr.clone();
                            let timeout_app = app_for_err.clone();
                            let timeout_recording_signal = recording_signal.clone();
                            let timeout_processing = processing_flag.clone();
                            let timeout_auto_tone_override = auto_tone_override.clone();
                            let timeout_focused_window_id = focused_window_id.clone();
                            let timeout_active_app = active_app.clone();
                            let timeout_ducker = audio_ducker.clone();

                            let handle = tauri::async_runtime::spawn(async move {
                                use std::sync::atomic::Ordering;
                                use tauri::Emitter;

                                tokio::time::sleep(std::time::Duration::from_secs(max_secs as u64))
                                    .await;

                                // Only fire if still recording (user may have stopped manually just as timer fired)
                                if timeout_recording_signal.poll_stop() != StopPoll::Ready {
                                    return;
                                }

                                // Restore other apps' audio
                                if let Err(e) = timeout_ducker.restore() {
                                    eprintln!("audio restore failed (non-fatal): {e}");
                                }

                                let pcm_data = match timeout_recorder.stop() {
                                    Ok(data) => data,
                                    Err(e) => {
                                        eprintln!("timeout: audio stop error: {e}");
                                        let ctrl = timeout_controller.lock().await;
                                        ctrl.reset();
                                        timeout_processing.store(false, Ordering::SeqCst);
                                        return;
                                    }
                                };

                                // Notify frontend that this was an auto-stop
                                let _ = timeout_app.emit("recording-timed-out", max_secs);

                                do_stop_recording(
                                    timeout_app,
                                    timeout_controller,
                                    timeout_clipboard,
                                    timeout_keyboard,
                                    timeout_settings,
                                    timeout_history,
                                    timeout_dictionary,
                                    timeout_license_mgr,
                                    pcm_data,
                                    timeout_processing,
                                    timeout_focused_window_id,
                                    timeout_active_app,
                                )
                                .await;

                                // Clear auto-tone override after timeout stop.
                                *timeout_auto_tone_override.lock().await = None;
                            });

                            *timeout_handle.lock().await = Some(handle);
                        }
                    }
                    Err(e) => {
                        let msg = format_audio_error(&e);
                        eprintln!("audio start error: {e}");
                        let _ = app_for_err
                            .emit("pipeline-state", &PipelineState::Error { message: msg });
                        recording_signal.mark_start_failed();
                        processing_flag.store(false, Ordering::SeqCst);
                    }
                }
            });
        }
        HotkeyAction::Stop => {
            // A Release with no Press in flight has nothing to stop. Spawning a
            // waiter here is what used to kill the *next* recording.
            if !state.recording_signal.has_active_attempt() {
                eprintln!("hotkey: release without a matching press, ignoring");
                return;
            }

            let controller = state.controller.clone();
            let recorder = state.recorder.clone();
            let clipboard = state.clipboard.clone();
            let keyboard = state.keyboard.clone();
            let settings = state.settings.clone();
            let history = state.history.clone();
            let dictionary = state.dictionary.clone();
            let license_mgr = state.license_manager.clone();
            let app_handle = app.clone();
            let recording_signal = state.recording_signal.clone();
            let processing_flag = processing.clone();
            let timeout_handle = state.recording_timeout_handle.clone();
            let auto_tone_override = state.auto_tone_override.clone();
            // Capture focused window and active app for paste focus restore / terminal detection.
            #[cfg(target_os = "linux")]
            let focused_window_id = crate::active_window::get_focused_window_id();
            #[cfg(not(target_os = "linux"))]
            let focused_window_id: Option<String> = None;
            let active_app = crate::active_window::get_active_app_name();
            let audio_ducker = state.audio_ducker.clone();

            tauri::async_runtime::spawn(async move {
                use std::sync::atomic::Ordering;

                // Wait for recording to actually start before stopping.
                // Without this, the release can race ahead of the press async task.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
                loop {
                    match recording_signal.poll_stop() {
                        StopPoll::Ready => break,
                        // The start task bailed out (quota, mic error) and
                        // already cleaned up; nothing to stop.
                        StopPoll::Abandon => return,
                        StopPoll::Pending => {
                            if tokio::time::Instant::now() >= deadline {
                                eprintln!("recording never started, aborting release handler");
                                recording_signal.mark_start_failed();
                                let ctrl = controller.lock().await;
                                ctrl.reset();
                                drop(ctrl);
                                processing_flag.store(false, Ordering::SeqCst);
                                return;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    }
                }

                // Restore other apps' audio
                if let Err(e) = audio_ducker.restore() {
                    eprintln!("audio restore failed (non-fatal): {e}");
                }

                // Abort the auto-stop timeout — user stopped manually.
                let handle = timeout_handle.lock().await.take();
                if let Some(h) = handle {
                    h.abort();
                }

                let pcm_data = match recorder.stop() {
                    Ok(data) => data,
                    Err(e) => {
                        eprintln!("audio stop error: {e}");
                        let ctrl = controller.lock().await;
                        ctrl.reset();
                        drop(ctrl);
                        processing_flag.store(false, Ordering::SeqCst);
                        return;
                    }
                };

                do_stop_recording(
                    app_handle,
                    controller,
                    clipboard,
                    keyboard,
                    settings,
                    history,
                    dictionary,
                    license_mgr,
                    pcm_data,
                    processing_flag,
                    focused_window_id,
                    active_app,
                )
                .await;

                // Clear auto-tone override after session completes.
                *auto_tone_override.lock().await = None;
            });
        }
    }
}

/// Press/release handler for the Voice Edit hotkey.
///
/// Press: start recording.
/// Release: stop recording, copy the still-selected text, run STT + LLM edit
/// pipeline, then paste the result over the original selection.
fn handle_edit_hotkey_event(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    shortcut_state: ShortcutState,
    processing: &Arc<AtomicBool>,
    is_combo: bool,
) {
    let is_recording = state.recording_signal.is_recording();
    // Voice edit is always hold-to-record
    let action = resolve_action(
        shortcut_state,
        &RecordingMode::HoldToRecord,
        is_recording,
        is_combo,
    );

    match action {
        HotkeyAction::Ignore => {}

        HotkeyAction::Start => {
            if processing
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_err()
            {
                return;
            }

            let controller = state.controller.clone();
            let recorder = state.recorder.clone();
            let recording_signal = state.recording_signal.clone();
            let processing_flag = processing.clone();
            let app_for_err = app.clone();
            let audio_ducker = state.audio_ducker.clone();
            let settings = state.settings.clone();

            // Mark a start as in flight so the matching Release can wait for it.
            recording_signal.begin_start();

            tauri::async_runtime::spawn(async move {
                let ctrl = controller.lock().await;
                if let Err(e) = ctrl.on_start_recording() {
                    let _ = app_for_err.emit(
                        "pipeline-state",
                        &PipelineState::Error {
                            message: e.to_string(),
                        },
                    );
                    recording_signal.mark_start_failed();
                    processing_flag.store(false, Ordering::SeqCst);
                    return;
                }
                drop(ctrl);

                match recorder.start() {
                    Ok(()) => {
                        // Duck BEFORE announcing the recording (see handle_hotkey_event).
                        {
                            let s = settings.lock().await;
                            if s.audio_ducking_enabled {
                                if let Err(e) = audio_ducker.duck(s.audio_ducking_volume) {
                                    eprintln!("audio ducking failed (non-fatal): {e}");
                                }
                            }
                        }

                        recording_signal.mark_started();
                    }
                    Err(e) => {
                        let msg = format_audio_error(&e);
                        let _ = app_for_err
                            .emit("pipeline-state", &PipelineState::Error { message: msg });
                        recording_signal.mark_start_failed();
                        processing_flag.store(false, Ordering::SeqCst);
                    }
                }
            });
        }

        HotkeyAction::Stop => {
            if !state.recording_signal.has_active_attempt() {
                eprintln!("voice edit: release without a matching press, ignoring");
                return;
            }

            let controller = state.controller.clone();
            let recorder = state.recorder.clone();
            let clipboard = state.clipboard.clone();
            let keyboard = state.keyboard.clone();
            let settings = state.settings.clone();
            let history = state.history.clone();
            let dictionary = state.dictionary.clone();
            let license_mgr = state.license_manager.clone();
            let app_handle = app.clone();
            let recording_signal = state.recording_signal.clone();
            let processing_flag = processing.clone();
            let timeout_handle = state.recording_timeout_handle.clone();
            // Capture focused window and active app for paste focus restore / terminal detection.
            #[cfg(target_os = "linux")]
            let focused_window_id = crate::active_window::get_focused_window_id();
            #[cfg(not(target_os = "linux"))]
            let focused_window_id: Option<String> = None;
            let active_app = crate::active_window::get_active_app_name();
            let audio_ducker = state.audio_ducker.clone();

            tauri::async_runtime::spawn(async move {
                use std::sync::atomic::Ordering;

                // Wait for recording to actually start before stopping.
                let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
                loop {
                    match recording_signal.poll_stop() {
                        StopPoll::Ready => break,
                        StopPoll::Abandon => return,
                        StopPoll::Pending => {
                            if tokio::time::Instant::now() >= deadline {
                                eprintln!("voice edit: recording never started, aborting");
                                recording_signal.mark_start_failed();
                                let ctrl = controller.lock().await;
                                ctrl.reset();
                                drop(ctrl);
                                processing_flag.store(false, Ordering::SeqCst);
                                return;
                            }
                            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                        }
                    }
                }

                // Restore other apps' audio
                if let Err(e) = audio_ducker.restore() {
                    eprintln!("audio restore failed (non-fatal): {e}");
                }

                // Abort any active auto-stop timeout for this recording
                if let Some(h) = timeout_handle.lock().await.take() {
                    h.abort();
                }

                let pcm_data = match recorder.stop() {
                    Ok(data) => data,
                    Err(e) => {
                        eprintln!("voice edit: audio stop error: {e}");
                        let ctrl = controller.lock().await;
                        ctrl.reset();
                        drop(ctrl);
                        processing_flag.store(false, Ordering::SeqCst);
                        return;
                    }
                };

                // Let shortcut modifiers settle before issuing Copy. On Windows
                // combo shortcuts stop on Press, so the user may still be
                // releasing Ctrl/Shift while this task starts.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;

                let capture_clipboard = clipboard.clone();
                let capture_keyboard = keyboard.clone();
                let selected_text = match tokio::task::spawn_blocking(move || {
                    voxpen_core::input::paste::capture_selected_text(
                        capture_clipboard.as_ref(),
                        capture_keyboard.as_ref(),
                    )
                })
                .await
                {
                    Ok(Ok(Some(text))) => text,
                    Ok(Ok(None)) => {
                        let ctrl = controller.lock().await;
                        ctrl.emit_error(
                            "No text selected. Please select text before using Voice Edit."
                                .to_string(),
                        );
                        drop(ctrl);
                        processing_flag.store(false, Ordering::SeqCst);
                        return;
                    }
                    Ok(Err(e)) => {
                        let ctrl = controller.lock().await;
                        ctrl.emit_error(format!("Failed to copy selection: {e}"));
                        drop(ctrl);
                        processing_flag.store(false, Ordering::SeqCst);
                        return;
                    }
                    Err(e) => {
                        let ctrl = controller.lock().await;
                        ctrl.emit_error(format!("Failed to copy selection: {e}"));
                        drop(ctrl);
                        processing_flag.store(false, Ordering::SeqCst);
                        return;
                    }
                };

                do_voice_edit_stop(
                    app_handle,
                    controller,
                    clipboard,
                    keyboard,
                    settings,
                    history,
                    dictionary,
                    license_mgr,
                    pcm_data,
                    selected_text,
                    processing_flag,
                    focused_window_id,
                    active_app,
                )
                .await;
            });
        }
    }
}

/// Press/release handler for the Listen to My Command hotkey.
fn handle_listen_command_hotkey_event(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    shortcut_state: ShortcutState,
    processing: &Arc<AtomicBool>,
    is_combo: bool,
) {
    let is_recording = state.recording_signal.is_recording();
    let action = resolve_action(
        shortcut_state,
        &RecordingMode::HoldToRecord,
        is_recording,
        is_combo,
    );

    match action {
        HotkeyAction::Ignore => {}
        HotkeyAction::Start => start_listen_command_recording(app, state, processing),
        HotkeyAction::Stop => stop_listen_command_recording(app, state, processing),
    }
}

fn start_listen_command_recording(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    processing: &Arc<AtomicBool>,
) {
    if processing
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let controller = state.controller.clone();
    let recorder = state.recorder.clone();
    let recording_signal = state.recording_signal.clone();
    let processing_flag = processing.clone();
    let app_for_err = app.clone();
    let audio_ducker = state.audio_ducker.clone();
    let settings = state.settings.clone();

    recording_signal.begin_start();

    tauri::async_runtime::spawn(async move {
        let ctrl = controller.lock().await;
        if let Err(e) = ctrl.on_start_recording() {
            let _ = app_for_err.emit(
                "pipeline-state",
                &PipelineState::Error {
                    message: e.to_string(),
                },
            );
            recording_signal.mark_start_failed();
            processing_flag.store(false, Ordering::SeqCst);
            return;
        }
        drop(ctrl);

        match recorder.start() {
            Ok(()) => {
                // Duck BEFORE announcing the recording (see handle_hotkey_event).
                {
                    let s = settings.lock().await;
                    if s.audio_ducking_enabled {
                        if let Err(e) = audio_ducker.duck(s.audio_ducking_volume) {
                            eprintln!("listen command: audio ducking failed (non-fatal): {e}");
                        }
                    }
                }
                recording_signal.mark_started();
            }
            Err(e) => {
                let msg = format_audio_error(&e);
                let _ = app_for_err.emit("pipeline-state", &PipelineState::Error { message: msg });
                recording_signal.mark_start_failed();
                processing_flag.store(false, Ordering::SeqCst);
            }
        }
    });
}

fn stop_listen_command_recording(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    processing: &Arc<AtomicBool>,
) {
    if !state.recording_signal.has_active_attempt() {
        eprintln!("listen command: release without a matching press, ignoring");
        return;
    }

    let controller = state.controller.clone();
    let recorder = state.recorder.clone();
    let clipboard = state.clipboard.clone();
    let keyboard = state.keyboard.clone();
    let settings = state.settings.clone();
    let history = state.history.clone();
    let dictionary = state.dictionary.clone();
    let license_mgr = state.license_manager.clone();
    let app_handle = app.clone();
    let recording_signal = state.recording_signal.clone();
    let processing_flag = processing.clone();
    let timeout_handle = state.recording_timeout_handle.clone();
    #[cfg(target_os = "linux")]
    let focused_window_id = crate::active_window::get_focused_window_id();
    #[cfg(not(target_os = "linux"))]
    let focused_window_id: Option<String> = None;
    let active_app = crate::active_window::get_active_app_name();
    let audio_ducker = state.audio_ducker.clone();

    tauri::async_runtime::spawn(async move {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            match recording_signal.poll_stop() {
                StopPoll::Ready => break,
                StopPoll::Abandon => return,
                StopPoll::Pending => {
                    if tokio::time::Instant::now() >= deadline {
                        eprintln!("listen command: recording never started, aborting");
                        recording_signal.mark_start_failed();
                        let ctrl = controller.lock().await;
                        ctrl.reset();
                        drop(ctrl);
                        processing_flag.store(false, Ordering::SeqCst);
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        }

        if let Err(e) = audio_ducker.restore() {
            eprintln!("listen command: audio restore failed (non-fatal): {e}");
        }

        if let Some(h) = timeout_handle.lock().await.take() {
            h.abort();
        }

        let pcm_data = match recorder.stop() {
            Ok(data) => data,
            Err(e) => {
                eprintln!("listen command: audio stop error: {e}");
                let ctrl = controller.lock().await;
                ctrl.reset();
                drop(ctrl);
                processing_flag.store(false, Ordering::SeqCst);
                return;
            }
        };

        do_listen_command_stop(
            app_handle,
            controller,
            clipboard,
            keyboard,
            settings,
            history,
            dictionary,
            license_mgr,
            pcm_data,
            processing_flag,
            focused_window_id,
            active_app,
        )
        .await;
    });
}

/// Voice edit stop: STT the edit command, run LLM with voice-edit prompt,
/// paste the result to replace the original selection.
#[allow(clippy::too_many_arguments, unused_variables)]
async fn do_voice_edit_stop(
    app: tauri::AppHandle,
    controller: Arc<
        tokio::sync::Mutex<
            voxpen_core::pipeline::controller::PipelineController<
                crate::state::GroqSttProvider,
                crate::state::GroqLlmProvider,
            >,
        >,
    >,
    clipboard: Arc<dyn voxpen_core::input::clipboard::ClipboardManager>,
    keyboard: Arc<dyn voxpen_core::input::paste::KeySimulator>,
    settings: Arc<tokio::sync::Mutex<voxpen_core::pipeline::settings::Settings>>,
    history: Arc<crate::history::HistoryDb>,
    dictionary: Arc<crate::dictionary::DictionaryDb>,
    license_mgr: Arc<
        voxpen_core::licensing::LicenseManager<
            voxpen_core::licensing::DirectLemonSqueezy,
            crate::licensing::TauriLicenseStore,
            crate::licensing::SqliteUsageDb,
        >,
    >,
    pcm_data: Vec<i16>,
    selected_text: String,
    processing_flag: Arc<std::sync::atomic::AtomicBool>,
    focused_window_id: Option<String>,
    active_app: Option<String>,
) {
    use std::sync::atomic::Ordering;
    use tauri::Emitter;
    #[cfg(not(target_os = "linux"))]
    use voxpen_core::input::paste::paste_text;
    use voxpen_core::pipeline::prompts;
    use voxpen_core::pipeline::state::{Language, TonePreset};

    let pcm_len = pcm_data.len();

    // Skip very short recordings (<0.5s at 16kHz)
    if pcm_len < 8000 {
        let ctrl = controller.lock().await;
        ctrl.reset();
        processing_flag.store(false, Ordering::SeqCst);
        return;
    }

    // Skip silent recordings — prevents Whisper hallucinations when
    // the user presses the hotkey but doesn't speak.
    if voxpen_core::audio::is_silent(&pcm_data) {
        let ctrl = controller.lock().await;
        ctrl.reset();
        processing_flag.store(false, Ordering::SeqCst);
        return;
    }

    // Build vocabulary hint for STT
    let vocab_words = dictionary.get_words(500).unwrap_or_default();
    let stt_lang = {
        let s = settings.lock().await;
        s.stt_language.clone()
    };
    let vocabulary_hint =
        voxpen_core::pipeline::vocabulary::build_stt_hint(&vocab_words, &stt_lang);

    // STT-only: transcribe the edit command
    let ctrl = controller.lock().await;
    let edit_command = match ctrl
        .on_stop_recording_stt_only(pcm_data, vocabulary_hint)
        .await
    {
        Ok(text) => text,
        Err(e) => {
            eprintln!("voice edit: STT failed: {e}");
            ctrl.reset();
            drop(ctrl);
            processing_flag.store(false, Ordering::SeqCst);
            return;
        }
    };
    drop(ctrl);

    // Check VoiceInput usage quota
    let voice_status =
        license_mgr.check_category(voxpen_core::licensing::UsageCategory::VoiceInput);
    if voice_status == voxpen_core::licensing::UsageStatus::Exhausted {
        let ctrl = controller.lock().await;
        ctrl.emit_error(
            "Daily voice limit reached. Upgrade to Pro for unlimited access.".to_string(),
        );
        drop(ctrl);
        let _ = app.emit("usage-exhausted", ());
        processing_flag.store(false, Ordering::SeqCst);
        return;
    }

    // LLM: apply voice edit (30s timeout)
    let (refinement_provider, refinement_model, custom_base_url) = {
        let s = settings.lock().await;
        (
            s.refinement_provider.clone(),
            s.refinement_model.clone(),
            s.custom_base_url.clone(),
        )
    };

    let llm_key = match crate::state::get_api_key_from_handle(&app, &refinement_provider) {
        Ok(k) => k,
        Err(e) => {
            let ctrl = controller.lock().await;
            ctrl.emit_error(format!("LLM API key not configured: {e}"));
            drop(ctrl);
            processing_flag.store(false, Ordering::SeqCst);
            return;
        }
    };

    let chat_config = voxpen_core::api::groq::ChatConfig {
        api_key: llm_key,
        model: refinement_model,
        temperature: voxpen_core::api::groq::LLM_TEMPERATURE,
        max_tokens: voxpen_core::api::groq::LLM_MAX_TOKENS,
    };

    let user_message = prompts::voice_edit_user_message(&selected_text, &edit_command);

    let refine_result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        voxpen_core::pipeline::refine::refine(
            &user_message,
            &chat_config,
            &Language::Auto,
            &[],
            prompts::VOICE_EDIT_SYSTEM_PROMPT,
            &TonePreset::Custom,
            &refinement_provider,
            &custom_base_url,
            None,
        ),
    )
    .await;

    let edited_text = match refine_result {
        Ok(Ok(text)) => text,
        Ok(Err(e)) => {
            eprintln!("voice edit: LLM failed: {e}");
            let ctrl = controller.lock().await;
            ctrl.emit_error(format!("Voice edit failed: {e}"));
            drop(ctrl);
            processing_flag.store(false, Ordering::SeqCst);
            return;
        }
        Err(_) => {
            eprintln!("voice edit: LLM timed out");
            let ctrl = controller.lock().await;
            ctrl.emit_error("Voice edit timed out after 30s".to_string());
            drop(ctrl);
            processing_flag.store(false, Ordering::SeqCst);
            return;
        }
    };

    // Emit Refined state
    {
        let ctrl = controller.lock().await;
        ctrl.emit_refined(selected_text.clone(), edited_text.clone());
        drop(ctrl);
    }

    // Save to history
    let (auto_paste, history_entry) = {
        let s = settings.lock().await;
        let entry = voxpen_core::history::TranscriptionEntry {
            id: uuid::Uuid::new_v4().to_string(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            original_text: selected_text.clone(),
            refined_text: Some(edited_text.clone()),
            language: s.stt_language.clone(),
            audio_duration_ms: (pcm_len as u64 * 1000) / 16000,
            provider: s.stt_provider.clone(),
            status: voxpen_core::history::TranscriptionStatus::Completed,
            error_message: None,
            audio_path: None,
            kind: voxpen_core::history::TranscriptionKind::VoiceEdit,
            llm_provider: Some(s.refinement_provider.clone()),
            llm_model: Some(s.refinement_model.clone()),
        };
        (s.auto_paste, entry)
    };

    if let Err(e) = history.insert(&history_entry) {
        eprintln!("voice edit history insert error: {e}");
    }

    // Record usage
    let _ = license_mgr.record_usage(voxpen_core::licensing::UsageCategory::VoiceInput);
    let _ = license_mgr.record_usage(voxpen_core::licensing::UsageCategory::Refinement);
    let _ = app.emit("usage-updated", ());

    // Paste to replace selection
    if auto_paste {
        // Hide the overlay BEFORE pasting. On KDE Wayland, a visible
        // overlay window (even with focusable=false) blocks uinput key
        // events from reaching the user's focused app.
        {
            let ctrl = controller.lock().await;
            ctrl.reset();
            drop(ctrl);
        }
        // Give the compositor time to process the overlay hide.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        #[cfg(target_os = "linux")]
        {
            let original = clipboard.get_text().unwrap_or(None);
            let script_path = crate::paste_script_path(&app);
            let mut cmd = std::process::Command::new("setsid");
            cmd.arg(&script_path).arg(&edited_text);
            if let Some(ref orig) = original {
                cmd.arg(orig);
            }
            if let Some(ref wid) = focused_window_id {
                cmd.env("VOXPEN_WINDOW_ID", wid);
            }
            if let Some(ref app_name) = active_app {
                cmd.env("VOXPEN_ACTIVE_APP", app_name);
            }
            match cmd
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(_) => {}
                Err(e) => eprintln!("voice edit: paste script spawn failed: {e}"),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let text = edited_text.clone();
            let cb = clipboard.clone();
            let kb = keyboard.clone();
            match tokio::task::spawn_blocking(move || paste_text(cb.as_ref(), kb.as_ref(), &text))
                .await
            {
                Ok(Err(e)) => eprintln!("voice edit: paste failed: {e}"),
                Err(e) => eprintln!("voice edit: paste task panicked: {e}"),
                Ok(Ok(())) => {}
            }
        }
    }

    // Allow next hotkey press immediately after paste completes.
    processing_flag.store(false, Ordering::SeqCst);

    // Reset to idle after delay
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let ctrl = controller.lock().await;
    match ctrl.current_state() {
        PipelineState::Refined { .. } | PipelineState::Error { .. } => {
            ctrl.reset();
        }
        _ => {}
    }
    drop(ctrl);
}

#[allow(clippy::too_many_arguments, unused_variables)]
async fn do_listen_command_stop(
    app: tauri::AppHandle,
    controller: Arc<
        tokio::sync::Mutex<
            voxpen_core::pipeline::controller::PipelineController<
                crate::state::GroqSttProvider,
                crate::state::GroqLlmProvider,
            >,
        >,
    >,
    clipboard: Arc<dyn voxpen_core::input::clipboard::ClipboardManager>,
    keyboard: Arc<dyn voxpen_core::input::paste::KeySimulator>,
    settings: Arc<tokio::sync::Mutex<voxpen_core::pipeline::settings::Settings>>,
    history: Arc<crate::history::HistoryDb>,
    dictionary: Arc<crate::dictionary::DictionaryDb>,
    license_mgr: Arc<
        voxpen_core::licensing::LicenseManager<
            voxpen_core::licensing::DirectLemonSqueezy,
            crate::licensing::TauriLicenseStore,
            crate::licensing::SqliteUsageDb,
        >,
    >,
    pcm_data: Vec<i16>,
    processing_flag: Arc<std::sync::atomic::AtomicBool>,
    focused_window_id: Option<String>,
    active_app: Option<String>,
) {
    use std::sync::atomic::Ordering;
    use tauri::Emitter;
    #[cfg(not(target_os = "linux"))]
    use voxpen_core::input::paste::paste_text;

    let pcm_len = pcm_data.len();

    if pcm_len < 4000 {
        let ctrl = controller.lock().await;
        ctrl.emit_error(
            "Command recording was too short. Speak for at least 0.25 seconds.".to_string(),
        );
        drop(ctrl);
        processing_flag.store(false, Ordering::SeqCst);
        return;
    }

    if voxpen_core::audio::is_silent(&pcm_data) {
        let ctrl = controller.lock().await;
        ctrl.emit_error("No speech detected. Please try again.".to_string());
        drop(ctrl);
        processing_flag.store(false, Ordering::SeqCst);
        return;
    }

    let vocab_words = dictionary.get_words(500).unwrap_or_default();
    let (stt_lang, command_provider, command_model, command_custom_base_url, auto_paste) = {
        let s = settings.lock().await;
        (
            s.stt_language.clone(),
            s.refinement_provider.clone(),
            s.listen_command_model.clone(),
            s.custom_base_url.clone(),
            s.auto_paste,
        )
    };
    let vocabulary_hint =
        voxpen_core::pipeline::vocabulary::build_stt_hint(&vocab_words, &stt_lang);

    let ctrl = controller.lock().await;
    let spoken_command = match ctrl
        .on_stop_recording_stt_only(pcm_data, vocabulary_hint)
        .await
    {
        Ok(text) => text,
        Err(e) => {
            eprintln!("listen command: STT failed: {e}");
            ctrl.emit_error(e.to_string());
            drop(ctrl);
            processing_flag.store(false, Ordering::SeqCst);
            return;
        }
    };
    drop(ctrl);

    let voice_status =
        license_mgr.check_category(voxpen_core::licensing::UsageCategory::VoiceInput);
    if voice_status == voxpen_core::licensing::UsageStatus::Exhausted {
        let ctrl = controller.lock().await;
        ctrl.emit_error(
            "Daily voice limit reached. Upgrade to Pro for unlimited access.".to_string(),
        );
        drop(ctrl);
        let _ = app.emit("usage-exhausted", ());
        processing_flag.store(false, Ordering::SeqCst);
        return;
    }

    // v1 metering reuses the existing AI quota bucket to avoid a license schema migration.
    let command_status =
        license_mgr.check_category(voxpen_core::licensing::UsageCategory::Refinement);
    if command_status == voxpen_core::licensing::UsageStatus::Exhausted {
        let ctrl = controller.lock().await;
        ctrl.emit_error(
            "Daily AI command limit reached. Upgrade to Pro for unlimited access.".to_string(),
        );
        drop(ctrl);
        let _ = app.emit("usage-exhausted", ());
        processing_flag.store(false, Ordering::SeqCst);
        return;
    }

    let llm_key = match crate::state::get_api_key_from_handle(&app, &command_provider) {
        Ok(k) => k,
        Err(e) => {
            let ctrl = controller.lock().await;
            ctrl.emit_error(format!("Command LLM API key not configured: {e}"));
            drop(ctrl);
            processing_flag.store(false, Ordering::SeqCst);
            return;
        }
    };

    let chat_config = voxpen_core::api::groq::ChatConfig {
        api_key: llm_key,
        model: command_model.clone(),
        temperature: voxpen_core::api::groq::LLM_TEMPERATURE,
        max_tokens: 4096,
    };

    let generated = match tokio::time::timeout(
        std::time::Duration::from_secs(45),
        voxpen_core::pipeline::task_command::generate(
            &spoken_command,
            active_app.as_deref(),
            &chat_config,
            &command_provider,
            &command_custom_base_url,
        ),
    )
    .await
    {
        Ok(Ok(text)) => text,
        Ok(Err(e)) => {
            let ctrl = controller.lock().await;
            ctrl.emit_error(format!("Listen to My Command failed: {e}"));
            drop(ctrl);
            processing_flag.store(false, Ordering::SeqCst);
            return;
        }
        Err(_) => {
            let ctrl = controller.lock().await;
            ctrl.emit_error("Listen to My Command timed out after 45s".to_string());
            drop(ctrl);
            processing_flag.store(false, Ordering::SeqCst);
            return;
        }
    };

    {
        let ctrl = controller.lock().await;
        ctrl.emit_refined(spoken_command.clone(), generated.clone());
        drop(ctrl);
    }

    let entry = {
        let s = settings.lock().await;
        voxpen_core::history::TranscriptionEntry {
            id: uuid::Uuid::new_v4().to_string(),
            timestamp: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64,
            original_text: spoken_command,
            refined_text: Some(generated.clone()),
            language: s.stt_language.clone(),
            audio_duration_ms: (pcm_len as u64 * 1000) / 16000,
            provider: s.stt_provider.clone(),
            status: voxpen_core::history::TranscriptionStatus::Completed,
            error_message: None,
            audio_path: None,
            kind: voxpen_core::history::TranscriptionKind::ListenCommand,
            llm_provider: Some(command_provider.clone()),
            llm_model: Some(command_model.clone()),
        }
    };

    if let Err(e) = history.insert(&entry) {
        eprintln!("listen command history insert error: {e}");
    }

    let _ = license_mgr.record_usage(voxpen_core::licensing::UsageCategory::VoiceInput);
    // Same quota bucket as refinement in v1, but command mode uses separate provider/model settings.
    let _ = license_mgr.record_usage(voxpen_core::licensing::UsageCategory::Refinement);
    let _ = app.emit("usage-updated", ());

    if auto_paste {
        {
            let ctrl = controller.lock().await;
            ctrl.reset();
            drop(ctrl);
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        #[cfg(target_os = "linux")]
        {
            let original = clipboard.get_text().unwrap_or(None);
            let script_path = crate::paste_script_path(&app);
            let mut cmd = std::process::Command::new("setsid");
            cmd.arg(&script_path).arg(&generated);
            if let Some(ref orig) = original {
                cmd.arg(orig);
            }
            if let Some(ref wid) = focused_window_id {
                cmd.env("VOXPEN_WINDOW_ID", wid);
            }
            if let Some(ref app_name) = active_app {
                cmd.env("VOXPEN_ACTIVE_APP", app_name);
            }
            match cmd
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(_) => {}
                Err(e) => eprintln!("listen command: paste script spawn failed: {e}"),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let text = generated.clone();
            let cb = clipboard.clone();
            let kb = keyboard.clone();
            match tokio::task::spawn_blocking(move || paste_text(cb.as_ref(), kb.as_ref(), &text))
                .await
            {
                Ok(Err(e)) => eprintln!("listen command: paste failed: {e}"),
                Err(e) => eprintln!("listen command: paste task panicked: {e}"),
                Ok(Ok(())) => {}
            }
        }
    }

    processing_flag.store(false, Ordering::SeqCst);

    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    let ctrl = controller.lock().await;
    match ctrl.current_state() {
        PipelineState::Refined { .. } | PipelineState::Error { .. } => {
            ctrl.reset();
        }
        _ => {}
    }
    drop(ctrl);
}

/// Produce a user-friendly error message for audio failures.
///
/// On Windows, microphone permission denied surfaces as a generic WASAPI error.
/// We detect common patterns and suggest remediation steps.
fn format_audio_error(err: &voxpen_core::error::AppError) -> String {
    let msg = err.to_string();
    let lower = msg.to_lowercase();

    if lower.contains("access") || lower.contains("denied") || lower.contains("permission") {
        return format!(
            "Microphone access denied. Please enable microphone access in \
             Settings > Privacy & Security > Microphone. ({})",
            msg
        );
    }

    if lower.contains("no input device") {
        return "No microphone found. Please connect a microphone and try again.".to_string();
    }

    // WASAPI errors on Windows when mic permission is off
    if lower.contains("wasapi") || lower.contains("not activated") || lower.contains("0x80070005") {
        return format!(
            "Microphone access may be disabled. Please check \
             Settings > Privacy & Security > Microphone. ({})",
            msg
        );
    }

    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_debounce_single_key_repeat_release() {
        let key = SingleKeyState::new();

        assert!(key.on_press());
        assert!(key.on_release());

        // Linux key repeat can surface as Release immediately followed by
        // Press while the user is still holding the physical key.
        assert!(!key.on_press());
        assert!(!key.should_emit_debounced_release());

        assert!(key.on_release());
        assert!(key.should_emit_debounced_release());
    }

    #[test]
    fn should_ignore_duplicate_single_key_press_until_release() {
        let key = SingleKeyState::new();

        assert!(key.on_press());
        assert!(!key.on_press());
        assert!(key.on_release());
        assert!(key.should_emit_debounced_release());
    }

    #[test]
    fn should_reset_pending_single_key_release_when_disabled() {
        let key = SingleKeyState::new();

        assert!(key.on_press());
        assert!(key.on_release());
        key.reset();

        assert!(!key.should_emit_debounced_release());
        assert!(key.on_press());
    }

    #[test]
    fn should_toggle_hands_free_mode_on_press_only() {
        assert_eq!(
            resolve_action(ShortcutState::Pressed, &RecordingMode::Toggle, false, true),
            HotkeyAction::Start
        );
        assert_eq!(
            resolve_action(ShortcutState::Released, &RecordingMode::Toggle, true, true),
            HotkeyAction::Ignore
        );
        assert_eq!(
            resolve_action(ShortcutState::Pressed, &RecordingMode::Toggle, true, true),
            HotkeyAction::Stop
        );
    }

    #[test]
    fn should_ignore_single_key_toggle_auto_repeat_press() {
        let key = SingleKeyState::new();

        assert!(key.on_press());
        assert!(key.on_release());

        // A repeat press during the same physical hold cancels pending release
        // but must not emit a second Press that would toggle recording off.
        assert!(!key.on_press());
        assert!(!key.should_emit_debounced_release());
    }

    #[test]
    fn should_ignore_release_when_no_recording_attempt_is_active() {
        let signal = RecordingSignal::new();

        // A Release with no matching Press (e.g. the press was ignored while
        // the previous transcription was still processing) must not spawn a
        // stop task that lies in wait for the next recording.
        assert!(!signal.has_active_attempt());
        assert_eq!(signal.poll_stop(), StopPoll::Abandon);
    }

    #[test]
    fn should_wait_for_pending_start_then_claim_recording_once() {
        let signal = RecordingSignal::new();

        signal.begin_start();
        assert!(signal.has_active_attempt());
        assert!(!signal.is_recording());
        assert_eq!(signal.poll_stop(), StopPoll::Pending);

        signal.mark_started();
        assert!(signal.is_recording());
        assert_eq!(signal.poll_stop(), StopPoll::Ready);

        // The recording has been claimed: a second stop must not run.
        assert!(!signal.is_recording());
        assert!(!signal.has_active_attempt());
        assert_eq!(signal.poll_stop(), StopPoll::Abandon);
    }

    #[test]
    fn should_abandon_stop_when_start_fails() {
        let signal = RecordingSignal::new();

        signal.begin_start();
        signal.mark_start_failed();

        assert!(!signal.has_active_attempt());
        assert_eq!(signal.poll_stop(), StopPoll::Abandon);
    }

    #[test]
    fn should_not_let_stale_release_kill_next_recording() {
        let signal = RecordingSignal::new();

        // Stale release: nothing in flight, so the handler drops it.
        assert!(!signal.has_active_attempt());

        // Next real press/start proceeds untouched.
        signal.begin_start();
        signal.mark_started();
        assert!(signal.is_recording());

        // Only the matching release claims it.
        assert_eq!(signal.poll_stop(), StopPoll::Ready);
    }
}
