use serde::Serialize;
use tauri::Emitter;

#[cfg(windows)]
mod win;
mod sessions;
mod wslbuild;

#[cfg(windows)]
use win::{elevate as win_elevate, is_admin as win_is_admin, list_removable_drives, write_image_to_drive, DriveInfo};

#[derive(Serialize, Clone)]
pub struct UsbDrive {
    /// Raw device path, e.g. \\.\PhysicalDrive2 — the write target.
    device: String,
    /// First mounted letter, e.g. "E:".
    letter: String,
    /// Volume label or fallback text.
    label: String,
    /// Whole-disk size in bytes.
    size_bytes: u64,
}

#[tauri::command]
fn list_usb_drives() -> Result<Vec<UsbDrive>, String> {
    #[cfg(windows)]
    {
        let drives: Vec<DriveInfo> = list_removable_drives().map_err(|e| e.to_string())?;
        Ok(drives
            .into_iter()
            .map(|d| UsbDrive {
                device: d.device,
                letter: d.letter,
                label: d.label,
                size_bytes: d.size_bytes,
            })
            .collect())
    }
    #[cfg(not(windows))]
    Err("Поддерживается только Windows".into())
}

#[tauri::command]
fn is_admin() -> bool {
    #[cfg(windows)]
    return win_is_admin();
    #[cfg(not(windows))]
    false
}

#[tauri::command]
fn elevate(app: tauri::AppHandle) -> Result<bool, String> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        win_elevate(&exe).map_err(|e| e.to_string())?;
        app.exit(0);
        Ok(true)
    }
    #[cfg(not(windows))]
    Err("Поддерживается только Windows".into())
}

#[tauri::command]
fn image_size(path: String) -> Result<u64, String> {
    std::fs::metadata(&path)
        .map(|m| m.len())
        .map_err(|e| format!("Не удалось прочитать файл: {}", e))
}

#[tauri::command]
fn write_image(
    app: tauri::AppHandle,
    device: String,
    image_path: String,
) -> Result<(), String> {
    #[cfg(windows)]
    {
        // One progress event per 128 MiB keeps the UI smooth without flooding the IPC bridge.
        const REPORT_EVERY: u64 = 128 * 1024 * 1024;
        let sender = move |written: u64, total: u64| {
            let _ = app.emit(
                "flash-progress",
                serde_json::json!({ "written": written, "total": total }),
            );
        };
        write_image_to_drive(&device, &image_path, REPORT_EVERY, sender).map_err(|e| e.to_string())
    }
    #[cfg(not(windows))]
    {
        let _ = (app, device, image_path);
        Err("Поддерживается только Windows".into())
    }
}

#[cfg(windows)]
pub mod debug {
    pub fn probe_admin() -> bool {
        crate::win::is_admin()
    }
    pub fn probe_drives() -> Vec<String> {
        crate::win::probe_drives()
    }
}
#[cfg(not(windows))]
pub mod debug {
    pub fn probe_admin() -> bool { false }
    pub fn probe_drives() -> Vec<String> { vec![] }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // A flashing tool always needs raw disk access, so ask for elevation up front like Rufus
    // does. If the user declines the UAC prompt, the app exits instead of running half-blind.
    #[cfg(windows)]
    {
        let relaunched = std::env::var("GBOS_ELEVATED").is_ok();
        if !win::is_admin() && !relaunched {
            if let Ok(exe) = std::env::current_exe() {
                // SAFETY: single-threaded startup, the var only guards the relaunched copy.
                unsafe { std::env::set_var("GBOS_ELEVATED", "1") };
                if win::elevate(&exe).is_ok() {
                    return;
                }
                // Elevation declined: keep the app open so the user can browse the UI.
                unsafe { std::env::remove_var("GBOS_ELEVATED") };
            }
        }
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_http::init())
        .invoke_handler(tauri::generate_handler![
            list_usb_drives,
            is_admin,
            elevate,
            image_size,
            write_image,
            wslbuild::start_build,
            wslbuild::cancel_build,
            wslbuild::list_wsl_distros,
            wslbuild::install_builder_distro,
            wslbuild::get_setting,
            wslbuild::set_setting,
            wslbuild::find_gbos_stick,
            wslbuild::set_debug_logs,
            wslbuild::agent_run,
            wslbuild::agent_stop,
            wslbuild::agent_read_file,
            wslbuild::agent_write_file,
            sessions::list_sessions,
            sessions::save_session,
            sessions::delete_session
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
