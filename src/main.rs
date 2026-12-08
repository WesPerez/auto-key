#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod alt_diagnostics;
mod autostart;
mod combo;
mod config;
mod engine;
mod gui;
mod hook;
mod hotkey;
mod humanizer;
mod icon;
mod image_match;
mod input;
mod key_capture;
mod logging;
mod monitor;
mod output_gate;
mod overlay;
mod profiles;
mod rapid_fire;
mod raw_release;
mod release_recovery;
mod resident;
mod single_instance;
mod stealth;
mod taskbar;
mod timer;
mod tray;
mod window;
mod workflow;

use parking_lot::RwLock;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use windows::core::PCWSTR;
use windows::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};

pub const APP_USER_MODEL_ID: &str = "WesPerez.AutoKeyRust";

fn background_smoke() -> bool {
    std::env::var_os("AUTOKEY_BACKGROUND_SMOKE").is_some()
        && std::env::var_os("AUTOKEY_INSTANCE_ID").is_some()
        && std::env::var_os("AUTOKEY_APPDATA_ROOT").is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppCommand {
    Start,
    StartWorkflow,
    StartTask(u64),
    StartTaskShortcut(u64, u64),
    StopTask(u64),
    RunTaskOnce(u64),
    RunWorkflowStep(u64, usize),
    Stop,
    StopAutomatic,
    StopWorkflow,
    BindingChanged,
    Exit,
    ToggleRunning,
    ToggleWorkflow,
    ToggleTask(u64),
}

struct AppState {
    is_running: Arc<AtomicBool>,
    key_running: Arc<RwLock<Vec<bool>>>,
    config: Arc<RwLock<config::Config>>,
    preferences: Arc<RwLock<config::AppPreferences>>,
    bound_window: Arc<window::WindowBinding>,
    status: Arc<RwLock<String>>,
}

impl AppState {
    fn new(config: config::Config, preferences: config::AppPreferences, status: String) -> Self {
        Self {
            is_running: Arc::new(AtomicBool::new(false)),
            key_running: Arc::new(RwLock::new(vec![false; config::KEY_SLOT_COUNT])),
            config: Arc::new(RwLock::new(config)),
            preferences: Arc::new(RwLock::new(preferences)),
            bound_window: Arc::new(window::WindowBinding::default()),
            status: Arc::new(RwLock::new(status)),
        }
    }
}

fn main() {
    logging::install_panic_hook();
    if let Err(error) = run() {
        logging::log_error("fatal", &error);
        show_fatal_error(&error.to_string());
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let started_by_autostart = std::env::args_os().any(|arg| arg == "--autostart");
    let instance = match single_instance::SingleInstance::try_acquire(!started_by_autostart) {
        Ok(Some(instance)) => instance,
        Ok(None) => return Ok(()),
        Err(error) => {
            logging::log_error("single_instance", &error);
            return Err(error.into());
        }
    };

    logging::log_startup(started_by_autostart);
    logging::log_event("renderer", "requested=glow");
    configure_taskbar_identity();
    config::initialize_store()?;
    let session_log = logging::SessionLog::start();
    let alt_diagnostics = alt_diagnostics::Session::start();
    let mut preferences = config::load_preferences();
    let (mut initial_config, initial_status) =
        match config::load_named_config(&preferences.selected_config) {
            Ok(config) => {
                if let Ok(name) = config::existing_config_name(&preferences.selected_config) {
                    preferences.selected_config = name;
                }
                (
                    config,
                    format!("配置 [{}] 已加载", preferences.selected_config),
                )
            }
            Err(error) => {
                logging::log_error("load_initial_config", &error);
                preferences.selected_config = config::DEFAULT_CONFIG_NAME.to_owned();
                let fallback = config::load_named_config(config::DEFAULT_CONFIG_NAME);
                match fallback {
                    Ok(config) => (config, format!("无法加载配置, 已切换到默认 {error}")),
                    Err(inner) => {
                        logging::log_error("load_default_config", &inner);
                        (
                            config::Config::default(),
                            format!("无法加载任何配置: {inner}"),
                        )
                    }
                }
            }
        };

    let tasks = Arc::new(RwLock::new(workflow::store::load()?));
    workflow::shortcut::publish(&tasks.read());
    initial_config.workflow = Default::default();
    let state = Arc::new(AppState::new(initial_config, preferences, initial_status));
    let release_recovery = release_recovery::Session::start()?;
    let (command_tx, command_rx) = std::sync::mpsc::channel::<AppCommand>();
    let profile_switcher = profiles::ProfileSwitcher::spawn(
        state.config.clone(),
        tasks.clone(),
        state.preferences.clone(),
        state.status.clone(),
    )?;

    humanizer::init();
    let output = Arc::new(output_gate::OutputGate::default());
    let mut engine = engine::AutomationEngine::spawn(
        command_rx,
        command_tx.clone(),
        tasks.clone(),
        state.config.clone(),
        state.is_running.clone(),
        state.key_running.clone(),
        state.bound_window.clone(),
        state.status.clone(),
        state.preferences.clone(),
        profile_switcher.handle().edit_gate.clone(),
        output.clone(),
    )?;

    let hooks = if background_smoke() {
        None
    } else {
        match hook::GlobalHooks::install(
            command_tx.clone(),
            profile_switcher.handle(),
            state.bound_window.clone(),
            state.status.clone(),
        ) {
            Ok(hooks) => Some(hooks),
            Err(error) => {
                logging::log_error("global_hooks", &error);
                *state.status.write() = format!("全局快捷键不可用: {error}");
                None
            }
        }
    };

    let resident = resident::Resident::start(
        state.config.clone(),
        state.bound_window.clone(),
        output,
        state.status.clone(),
    )?;
    let overlay = overlay::Overlay::start(overlay::Source {
        binding: state.bound_window.clone(),
        #[cfg(test)]
        test_cards: None,
        running: state.is_running.clone(),
        active_profile: engine.active_profile(),
        preferences: state.preferences.clone(),
        profiles: profile_switcher.handle(),
    })?;
    let gui_result = gui::run_gui(
        tasks.clone(),
        state.config.clone(),
        state.preferences.clone(),
        command_tx.clone(),
        state.is_running.clone(),
        state.key_running.clone(),
        engine.active_profile(),
        engine.workflow_running(),
        engine.workflow_status(),
        engine.workflow_profile(),
        state.bound_window.clone(),
        state.status.clone(),
        instance.activation_handle(),
        started_by_autostart,
        profile_switcher.handle(),
    );

    logging::log_event(
        "gui_exit",
        if gui_result.is_ok() {
            "event loop returned normally"
        } else {
            "event loop returned an error"
        },
    );
    let _ = command_tx.send(AppCommand::Exit);
    drop(overlay);
    drop(resident);
    drop(hooks);
    drop(profile_switcher);
    engine.join();
    drop(release_recovery);
    drop(alt_diagnostics);

    gui_result?;
    logging::log_event("shutdown", "clean shutdown complete");
    session_log.finish();
    Ok(())
}

fn configure_taskbar_identity() {
    let app_id: Vec<u16> = APP_USER_MODEL_ID.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let _ = SetCurrentProcessExplicitAppUserModelID(PCWSTR(app_id.as_ptr()));
    }
}

fn show_fatal_error(message: &str) {
    let title: Vec<u16> = crate::obfstr!("启动失败")
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let message: Vec<u16> = format!("{message}\0").encode_utf16().collect();
    // SAFETY: Both UTF-16 strings are NUL-terminated for the duration of the call.
    unsafe {
        let _ = MessageBoxW(
            None,
            PCWSTR(message.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}
