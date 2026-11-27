// Learn more about Tauri commands at https://tauri.app/develop/calling-rust/
use input_engine;
use input_engine::profile::Profile;
use std::fs;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager};

// ---------------------------------------------------------------------------
// System tray
//
// The app lives in the notification area: closing the window (X, Alt+F4)
// only hides it, so the engine and the capture hotkey keep working in the
// background. Left-click on the tray icon brings the window back; the menu
// offers Show / Toggle capture / Quit. Quitting goes through the frontend
// ("quit-requested") so it can offer to save unsaved changes first.
// ---------------------------------------------------------------------------

/// Tray menu items, kept so the frontend can relabel them on locale change.
struct TrayItems {
    show: MenuItem<tauri::Wry>,
    toggle: MenuItem<tauri::Wry>,
    quit: MenuItem<tauri::Wry>,
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "Afficher Epic KM", true, None::<&str>)?;
    let toggle = MenuItem::with_id(app, "toggle_capture", "Activer / couper la capture", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quitter", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show, &toggle, &quit])?;

    let mut builder = TrayIconBuilder::with_id("main")
        .tooltip("Epic KM")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "toggle_capture" => input_engine::engine::toggle_capture_mode(),
            "quit" => {
                show_main_window(app);
                let _ = app.emit("quit-requested", ());
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    app.manage(TrayItems { show, toggle, quit });
    Ok(())
}

/// Relabel the tray menu (called by the frontend when the language changes).
#[tauri::command]
fn set_tray_labels(app: tauri::AppHandle, show: String, toggle: String, quit: String) {
    if let Some(items) = app.try_state::<TrayItems>() {
        let _ = items.show.set_text(show);
        let _ = items.toggle.set_text(toggle);
        let _ = items.quit.set_text(quit);
    }
}

/// Really exit the app (the window close button only hides to the tray).
#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    input_engine::engine::shutdown_watcher();
    app.exit(0);
}

// ---------------------------------------------------------------------------
// Window state persistence
//
// The window size (physical pixels) is stored in `window-state.json` inside
// the app data directory. It is restored on startup and saved only when the
// size actually changes. Resizes reported while the window is minimized or
// maximized are ignored so the last "normal" size is the one restored.
// ---------------------------------------------------------------------------

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq)]
struct WindowSizeState {
    width: u32,
    height: u32,
}

static LAST_SAVED_SIZE: std::sync::Mutex<Option<WindowSizeState>> = std::sync::Mutex::new(None);

fn window_state_path(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_data_dir()
        .ok()
        .map(|dir| dir.join("window-state.json"))
}

fn load_window_size(app: &tauri::AppHandle) -> Option<WindowSizeState> {
    let content = fs::read_to_string(window_state_path(app)?).ok()?;
    serde_json::from_str(&content).ok()
}

fn save_window_size(app: &tauri::AppHandle, size: WindowSizeState) {
    if let Some(path) = window_state_path(app) {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&size) {
            let _ = fs::write(path, json);
        }
    }
}

fn profiles_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let app_data = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to get app data dir: {}", e))?;
    let dir = app_data.join("profiles");
    if !dir.exists() {
        fs::create_dir_all(&dir)
            .map_err(|e| format!("Failed to create profiles dir: {}", e))?;
    }
    Ok(dir)
}

#[tauri::command]
fn save_profile(app: tauri::AppHandle, name: String, data: serde_json::Value) -> Result<(), String> {
    let dir = profiles_dir(&app)?;
    let safe_name = name.replace('/', "_").replace('\\', "_");
    let path = dir.join(format!("{}.json", safe_name));
    let json = serde_json::to_string_pretty(&data)
        .map_err(|e| format!("Failed to serialize profile: {}", e))?;
    fs::write(&path, json)
        .map_err(|e| format!("Failed to write profile file: {}", e))
}

#[tauri::command]
fn load_profile(app: tauri::AppHandle, name: String) -> Result<serde_json::Value, String> {
    let dir = profiles_dir(&app)?;
    let safe_name = name.replace('/', "_").replace('\\', "_");
    let path = dir.join(format!("{}.json", safe_name));
    let content = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read profile '{}': {}", name, e))?;
    serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse profile '{}': {}", name, e))
}

#[tauri::command]
fn list_profiles(app: tauri::AppHandle) -> Result<Vec<String>, String> {
    let dir = profiles_dir(&app)?;
    let mut profiles = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.ends_with(".json") {
                    profiles.push(name.trim_end_matches(".json").to_string());
                }
            }
        }
    }
    profiles.sort();
    Ok(profiles)
}

#[tauri::command]
fn delete_profile(app: tauri::AppHandle, name: String) -> Result<(), String> {
    let dir = profiles_dir(&app)?;
    let safe_name = name.replace('/', "_").replace('\\', "_");
    let path = dir.join(format!("{}.json", safe_name));
    if path.exists() {
        fs::remove_file(&path)
            .map_err(|e| format!("Failed to delete profile '{}': {}", name, e))
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Filesystem browsing for the in-app file picker
//
// The app renders its own open/save dialogs instead of the OS-native ones,
// so the frontend needs a way to walk directories. `DirEntry.path` carries
// the absolute path so the frontend never has to join path segments itself.
// ---------------------------------------------------------------------------

#[derive(serde::Serialize)]
struct DirEntry {
    name: String,
    path: String,
    is_dir: bool,
}

/// List a directory's contents: directories first, then files, each group
/// sorted alphabetically (case-insensitive).
#[tauri::command]
fn list_dir(path: String) -> Result<Vec<DirEntry>, String> {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    for entry in fs::read_dir(&path)
        .map_err(|e| format!("Failed to read directory '{}': {}", path, e))?
        .flatten()
    {
        let item = DirEntry {
            name: entry.file_name().to_string_lossy().to_string(),
            path: entry.path().to_string_lossy().to_string(),
            is_dir: entry.file_type().map(|t| t.is_dir()).unwrap_or(false),
        };
        if item.is_dir {
            dirs.push(item);
        } else {
            files.push(item);
        }
    }
    let by_name = |a: &DirEntry, b: &DirEntry| a.name.to_lowercase().cmp(&b.name.to_lowercase());
    dirs.sort_by(by_name);
    files.sort_by(by_name);
    dirs.extend(files);
    Ok(dirs)
}

#[tauri::command]
fn parent_dir(path: String) -> Option<String> {
    std::path::Path::new(&path)
        .parent()
        .map(|p| p.to_string_lossy().to_string())
}

/// Filesystem roots offered when the picker reaches a drive root — on
/// Windows, every drive letter that exists; elsewhere, just `/`.
#[tauri::command]
fn list_roots() -> Vec<DirEntry> {
    #[cfg(target_os = "windows")]
    {
        ('A'..='Z')
            .map(|c| format!("{}:\\", c))
            .filter(|p| std::path::Path::new(p).exists())
            .map(|p| DirEntry {
                name: p.trim_end_matches('\\').to_string(),
                path: p,
                is_dir: true,
            })
            .collect()
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec![DirEntry {
            name: "/".to_string(),
            path: "/".to_string(),
            is_dir: true,
        }]
    }
}

/// Starting location for the in-app file picker (Documents, else home).
#[tauri::command]
fn default_dir(app: tauri::AppHandle) -> String {
    app.path()
        .document_dir()
        .ok()
        .or_else(|| app.path().home_dir().ok())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default()
}

/// Export the given profile data to an arbitrary file path (user-chosen via
/// a save dialog on the frontend).
#[tauri::command]
fn export_profile(path: String, data: serde_json::Value) -> Result<(), String> {
    let json = serde_json::to_string_pretty(&data)
        .map_err(|e| format!("Failed to serialize profile: {}", e))?;
    fs::write(&path, json)
        .map_err(|e| format!("Failed to write profile file: {}", e))
}

/// Import a profile from an arbitrary file path (user-chosen via an open
/// dialog on the frontend). Unlike `load_profile`, this reads the actual
/// selected file and copies it into the internal profiles directory so it
/// immediately shows up in the saved-profiles list, without needing to
/// restart the app. Returns the name under which the profile was saved.
#[tauri::command]
fn import_profile(app: tauri::AppHandle, path: String) -> Result<String, String> {
    let content = fs::read_to_string(&path)
        .map_err(|e| format!("Failed to read profile file: {}", e))?;
    let data: serde_json::Value = serde_json::from_str(&content)
        .map_err(|e| format!("Failed to parse profile file: {}", e))?;

    let stem = std::path::Path::new(&path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Profil")
        .to_string();

    let dir = profiles_dir(&app)?;
    let safe_name = stem.replace('/', "_").replace('\\', "_");
    let dest = dir.join(format!("{}.json", safe_name));
    let json = serde_json::to_string_pretty(&data)
        .map_err(|e| format!("Failed to serialize profile: {}", e))?;
    fs::write(&dest, json)
        .map_err(|e| format!("Failed to write profile file: {}", e))?;

    Ok(safe_name)
}

#[tauri::command]
fn center_cursor() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SetCursorPos, SM_CXSCREEN, SM_CYSCREEN};
        unsafe {
            let cx = GetSystemMetrics(SM_CXSCREEN);
            let cy = GetSystemMetrics(SM_CYSCREEN);
            SetCursorPos(cx / 2, cy / 2)
                .map_err(|e| format!("SetCursorPos failed: {}", e))
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

#[tauri::command]
fn show_cursor(show: bool) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::ShowCursor;
        unsafe {
            if show {
                while ShowCursor(true) < 0 {}
            } else {
                while ShowCursor(false) >= 0 {}
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = show;
        Ok(())
    }
}

/// Returns the ViGEmBus driver status:
/// - "not-installed": service not found on the system
/// - "not-responding": service exists but the bus rejects clients
///   (typically right after installation, before the required reboot)
/// - "ok": driver present and accepting clients
#[tauri::command]
fn check_vigembus() -> String {
    #[cfg(target_os = "windows")]
    {
        use std::process::Command;
        // sc query ViGEmBus returns exit code 0 if the service exists
        let installed = Command::new("sc")
            .args(["query", "ViGEmBus"])
            .output()
            .map(|out| out.status.success())
            .unwrap_or(false);
        if !installed {
            return "not-installed".to_string();
        }
        // Functional check: can we actually open a bus connection?
        if input_engine::engine::vigem_available() {
            "ok".to_string()
        } else {
            "not-responding".to_string()
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Linux has no ViGEmBus; the virtual gamepad is created via the
        // kernel uinput module instead. Reuse the same status vocabulary:
        // "not-installed" means /dev/uinput is missing/inaccessible.
        if input_engine::engine::vigem_available() {
            "ok".to_string()
        } else {
            "not-installed".to_string()
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        "not-installed".to_string()
    }
}

#[tauri::command]
fn init_watcher(app: tauri::AppHandle, profile: Profile) -> Result<String, String> {
    input_engine::engine::init_watcher(profile)?;

    // Set up capture mode callback to emit events to frontend
    let app_handle = app.clone();
    input_engine::engine::set_capture_mode_callback(Box::new(move |active| {
        let _ = app_handle.emit("capture-mode-changed", active);
    }));

    // Forward engine diagnostics (hotkey registration, ViGEm status…) so the
    // UI can display them instead of failing silently
    let app_handle_logs = app.clone();
    input_engine::engine::set_log_callback(Box::new(move |msg| {
        let _ = app_handle_logs.emit("engine-log", msg.to_string());
    }));

    Ok("Watcher initialized".to_string())
}

/// Toggle capture mode from the UI (same effect as the global hotkey).
#[tauri::command]
fn toggle_capture() -> Result<(), String> {
    input_engine::engine::toggle_capture_mode();
    Ok(())
}

#[tauri::command]
fn shutdown_watcher() -> Result<String, String> {
    input_engine::engine::shutdown_watcher();
    Ok("Watcher shutdown".to_string())
}

#[tauri::command]
fn reload_profile(profile: Profile) -> Result<String, String> {
    input_engine::engine::reload_profile(profile)?;
    Ok("Profile reloaded".to_string())
}

/// Temporarily unregister the global capture hotkey (while the UI captures a
/// new key assignment, so the old hotkey cannot fire mid-assignment).
#[tauri::command]
fn suspend_hotkey() -> Result<(), String> {
    input_engine::engine::suspend_hotkey();
    Ok(())
}

/// Re-register the global capture hotkey from the current profile.
#[tauri::command]
fn resume_hotkey() -> Result<(), String> {
    input_engine::engine::resume_hotkey();
    Ok(())
}

#[tauri::command]
fn is_engine_running() -> bool {
    input_engine::engine::is_running()
}

#[tauri::command]
fn is_capture_mode_active() -> bool {
    input_engine::engine::is_capture_mode_active()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            // Restore the last saved window size, if any
            let app_handle = app.handle();
            if let Some(window) = app_handle.get_webview_window("main") {
                if let Some(state) = load_window_size(app_handle) {
                    *LAST_SAVED_SIZE.lock().unwrap() = Some(state);
                    let _ = window.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(
                        state.width,
                        state.height,
                    )));
                }
            }
            setup_tray(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            match event {
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    // Close = hide to the system tray; the engine keeps
                    // running. Quitting is done from the tray menu.
                    api.prevent_close();
                    let _ = window.hide();
                }
                tauri::WindowEvent::Resized(size) => {
                    // Never persist degenerate sizes or resizes from minimize/maximize
                    if size.width == 0 || size.height == 0 {
                        return;
                    }
                    if window.is_minimized().unwrap_or(false)
                        || window.is_maximized().unwrap_or(false)
                    {
                        return;
                    }
                    let new_size = WindowSizeState {
                        width: size.width,
                        height: size.height,
                    };
                    let mut last = LAST_SAVED_SIZE.lock().unwrap();
                    // Save only when the size actually differs from the last saved one
                    if *last != Some(new_size) {
                        *last = Some(new_size);
                        save_window_size(window.app_handle(), new_size);
                    }
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            set_tray_labels,
            quit_app,
            check_vigembus,
            init_watcher,
            shutdown_watcher,
            reload_profile,
            is_engine_running,
            is_capture_mode_active,
            center_cursor,
            show_cursor,
            toggle_capture,
            suspend_hotkey,
            resume_hotkey,
            save_profile,
            load_profile,
            list_profiles,
            delete_profile,
            export_profile,
            import_profile,
            list_dir,
            parent_dir,
            list_roots,
            default_dir
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
