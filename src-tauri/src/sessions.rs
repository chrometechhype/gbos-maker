//! Persistent AI-agent chat sessions, stored as JSON in the app data dir.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tauri::Manager;

#[derive(Serialize, Deserialize, Clone)]
pub struct SessionMsg {
    pub role: String,
    pub text: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct SessionFile {
    pub id: String,
    pub title: String,
    pub updated: u64,
    pub msgs: Vec<SessionMsg>,
}

fn sessions_dir(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    let dir = dir.join("sessions");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn sanitize_id(id: &str) -> String {
    id.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect()
}

#[tauri::command]
pub fn list_sessions(app: tauri::AppHandle) -> Result<Vec<SessionFile>, String> {
    let dir = sessions_dir(&app)?;
    let mut out: Vec<SessionFile> = Vec::new();
    for entry in std::fs::read_dir(&dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if path.extension().map_or(true, |e| e != "json") {
            continue;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(s) = serde_json::from_str::<SessionFile>(&text) {
                out.push(s);
            }
        }
    }
    out.sort_by(|a, b| b.updated.cmp(&a.updated));
    Ok(out)
}

#[tauri::command]
pub fn save_session(
    app: tauri::AppHandle,
    id: String,
    title: String,
    msgs: Vec<SessionMsg>,
) -> Result<(), String> {
    let id = sanitize_id(&id);
    if id.is_empty() {
        return Err("Пустой id сессии".into());
    }
    let dir = sessions_dir(&app)?;
    let file = SessionFile {
        id: id.clone(),
        title,
        updated: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        msgs,
    };
    std::fs::write(dir.join(format!("{}.json", id)), serde_json::to_vec(&file).unwrap())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_session(app: tauri::AppHandle, id: String) -> Result<(), String> {
    let id = sanitize_id(&id);
    let dir = sessions_dir(&app)?;
    let _ = std::fs::remove_file(dir.join(format!("{}.json", id)));
    Ok(())
}

// Keep BTreeMap imported for potential future index use.
#[allow(dead_code)]
type _Unused = BTreeMap<String, String>;
