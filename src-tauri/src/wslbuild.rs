//! WSL build orchestration: the app drives a Linux distro (any installed one,
//! not a hard-coded name) to clone gbos-x86, install docker and run build.sh,
//! streaming every output line to the UI as `build-log` events.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use serde::Serialize;
use tauri::{Emitter, Manager};

static CANCELLED: AtomicBool = AtomicBool::new(false);
/// True while a build is running: drives the log watchdog thread.
static BUILD_ACTIVE: AtomicBool = AtomicBool::new(false);
/// The running wsl.exe child, so cancel can kill it even during silent phases.
static RUNNING_CHILD: Mutex<Option<Child>> = Mutex::new(None);
/// The AI agent's current wsl.exe child, killable via agent_stop().
static AGENT_CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// Watchdog: while the build runs, emit a status line every 20 s so the
/// silent phases (recovery extraction, docker) never look frozen.
fn spawn_watchdog(app: tauri::AppHandle, distro: String) {
    std::thread::spawn(move || {
        let parts_dir = format!(r"\\wsl$\{}\root\gbos-x86\lapis\parts", distro);
        let dist_dir = format!(r"\\wsl$\{}\root\gbos-x86\dist", distro);
        let started = std::time::Instant::now();
        while BUILD_ACTIVE.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_secs(20));
            if !BUILD_ACTIVE.load(Ordering::Relaxed) {
                break;
            }
            let elapsed = started.elapsed().as_secs();
            let parts_gb = dir_size_gb(&parts_dir);
            let dist_gb = dir_size_gb(&dist_dir);
            let _ = app.emit(
                "build-log",
                format!("[статус] {}-я минута сборки · извлечено разделов: {} ГБ · образ: {} ГБ",
                    elapsed / 60, parts_gb, dist_gb),
            );
        }
    });
}

fn dir_size_gb(path: &str) -> String {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(path) {
        for e in entries.flatten() {
            if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    if total == 0 {
        "—".into()
    } else {
        format!("{:.1}", total as f64 / 1e9)
    }
}

/// wsl.exe prints UTF-16LE; decode that, falling back to lossy UTF-8.
fn decode_wsl(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes.len() % 2 == 0 && bytes.iter().filter(|b| **b == 0).count() > bytes.len() / 4 {
        let utf16: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&utf16)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn wsl(args: &[&str]) -> Result<String, String> {
    let out = Command::new("wsl")
        .args(args)
        .output()
        .map_err(|e| format!("Не удалось запустить wsl.exe: {}", e))?;
    if !out.status.success() && out.stdout.is_empty() {
        return Err(decode_wsl(&out.stderr));
    }
    Ok(decode_wsl(&out.stdout))
}

/// Pick a usable distro: prefer Ubuntu, else the first non-docker-desktop one.
pub fn pick_distro() -> Result<String, String> {
    let out = wsl(&["-l", "-q"])?;
    let names: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect();
    if names.is_empty() {
        return Err(
            "WSL не установлен или нет ни одного дистрибутива. Установи его командой \
             `wsl --install -d Ubuntu` в терминале и перезагрузи ПК."
                .into(),
        );
    }
    Ok(names
        .iter()
        .find(|n| n.eq_ignore_ascii_case("Ubuntu"))
        .cloned()
        .unwrap_or_else(|| names[0].clone()))
}

#[derive(Serialize, Clone)]
pub struct BuildResult {
    pub distro: String,
    pub image_path: String,
}

/// All installed WSL distro names, for the picker in the UI.
#[tauri::command]
pub fn list_wsl_distros() -> Result<Vec<String>, String> {
    let out = wsl(&["-l", "-q"])?;
    Ok(out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.eq_ignore_ascii_case("docker-desktop"))
        .map(String::from)
        .collect())
}

/// Install a dedicated fresh Ubuntu distro for builds (no user data touched),
/// initializing it non-interactively as root.
#[tauri::command]
pub fn install_builder_distro(app: tauri::AppHandle) -> Result<(), String> {
    std::thread::spawn(move || {
        let report = |msg: &str| emit_log(&app, msg);
        let finish = |phase: &str, extra: &str| {
            let _ = app.emit(
                "build-state",
                serde_json::json!({ "phase": phase, "distro": extra }),
            );
        };

        report("== Ставлю свежий Ubuntu для сборки (скачивается ~500 МБ) ==");
        let out = Command::new("wsl")
            .args(["--install", "Ubuntu", "--no-launch"])
            .output();
        match out {
            Ok(o) => report(&format!("wsl --install: {}", decode_wsl(&o.stdout).trim())),
            Err(e) => {
                finish("error", &format!("Не удалось установить Ubuntu: {}", e));
                return;
            }
        }

        // First launch initializes the distro; `-u root` skips the OOBE user prompt.
        report("== Инициализирую дистрибутив ==");
        let init = Command::new("wsl")
            .args(["-d", "Ubuntu", "-u", "root", "--", "true"])
            .output();
        if init.map(|o| o.status.success()).unwrap_or(false) {
            report("Ubuntu готов. Можно жать «Собрать образ» и выбрать его в списке.");
            finish("distro-ready", "Ubuntu");
        } else {
            report(
                "Дистрибутив скачан, но требует первого запуска: открой Ubuntu в меню Пуск \
                 один раз (создастся пользователь), затем вернись и выбери его в списке.",
            );
            finish("distro-ready", "Ubuntu");
        }
    });
    Ok(())
}

fn emit_log(app: &tauri::AppHandle, line: &str) {
    // Tools like curl redraw one line with \r; keep only the newest frame.
    if let Some(frame) = line.split('\r').rev().find(|s| !s.trim().is_empty()) {
        let _ = app.emit("build-log", frame.trim_end_matches(['\r', '\n']));
    }
}

fn run_step(app: &tauri::AppHandle, distro: &str, script: &str, stdin_data: Option<&str>) -> Result<(), String> {
    // One retry: wsl.exe sometimes dies abnormally (code -1) when the VM is
    // still waking up or a previous terminate is settling.
    let mut attempt = 0;
    loop {
        attempt += 1;
        match run_step_once(app, distro, script, stdin_data) {
            Err(e) if attempt < 2 && e.contains("Some(-1)") => {
                emit_log(app, "[wsl перезапустился, повторяю шаг…]");
                std::thread::sleep(std::time::Duration::from_secs(3));
            }
            other => return other,
        }
    }
}

fn run_step_once(app: &tauri::AppHandle, distro: &str, script: &str, stdin_data: Option<&str>) -> Result<(), String> {
    let child = Command::new("wsl")
        .args(["-d", distro, "-u", "root", "--", "bash", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Не удалось запустить wsl.exe: {}", e))?;

    let mut child = child;
    if let Some(data) = stdin_data {
        if let Some(mut si) = child.stdin.take() {
            let _ = si.write_all(data.as_bytes());
        }
    }
    // Closing our end lets build.sh's prompts see EOF instead of waiting.
    drop(child.stdin.take());

    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    {
        let mut slot = RUNNING_CHILD.lock().unwrap();
        *slot = Some(child);
    }

    // Forward stderr into the same log stream so a full pipe can't deadlock.
    let app2 = app.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stderr);
        let mut line = Vec::new();
        loop {
            line.clear();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => emit_log(&app2, &String::from_utf8_lossy(&line)),
            }
        }
    });

    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    let mut cancelled = false;
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {
                emit_log(app, &String::from_utf8_lossy(&line));
                if CANCELLED.load(Ordering::Relaxed) {
                    cancelled = true;
                    break;
                }
            }
            Err(e) => emit_log(app, &format!("[ошибка чтения вывода: {}]", e)),
        }
    }

    let mut child = RUNNING_CHILD.lock().unwrap().take().expect("child present");
    if cancelled {
        let _ = child.kill();
        CANCELLED.store(false, Ordering::Relaxed);
        let _ = child.wait();
        return Err("Сборка отменена".into());
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!(
            "Шаг завершился с ошибкой (код {:?}). Подробности — в логе выше.",
            status.code()
        ));
    }
    Ok(())
}

/// Long-running build; runs on a background thread, UI listens to events.
#[tauri::command]
pub fn start_build(app: tauri::AppHandle, distro: Option<String>, recovery_zip: Option<String>) -> Result<(), String> {
    CANCELLED.store(false, Ordering::Relaxed);
    let distro = match distro {
        Some(d) if !d.trim().is_empty() => d,
        _ => pick_distro()?,
    };
    let _ = app.emit("build-state", serde_json::json!({ "phase": "prepare", "distro": distro }));
    BUILD_ACTIVE.store(true, Ordering::Relaxed);
    spawn_watchdog(app.clone(), distro.clone());

    std::thread::spawn(move || {
        let result = (|| -> Result<BuildResult, String> {
            // 1. Docker: install if missing, make sure the daemon is up.
            emit_log(&app, "== Проверяю Docker ==");
            run_step(
                &app,
                &distro,
                "command -v docker >/dev/null 2>&1 || { apt-get update -qq && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq docker.io; }; \
                 (service docker start || dockerd >/tmp/dockerd.log 2>&1 &) ; sleep 3; docker info >/dev/null 2>&1 && echo DOCKER_OK",
                None,
            )?;

            // 2. Source tree.
            emit_log(&app, "== Готовлю исходники gbos-x86 ==");
            run_step(
                &app,
                &distro,
                "cd /root && { [ -d gbos-x86/.git ] && git -C gbos-x86 pull --ff-only || git clone --depth 1 https://github.com/linuxkid473/gbos-x86; }",
                None,
            )?;

            // 2b. A user-supplied Google recovery.zip: drop it where build.sh
            // looks, and its sha check skips the 7.7 GB download entirely.
            if let Some(zip) = recovery_zip.as_deref() {
                emit_log(&app, "== Подставляю твой recovery.zip ==");
                let dest = format!(r"\\wsl$\{}\root\gbos-x86\lapis\recovery.zip", distro);
                std::fs::copy(zip, &dest)
                    .map_err(|e| format!("Не удалось скопировать zip в WSL ({}): {}", dest, e))?;
                emit_log(&app, "recovery.zip на месте — build.sh проверит sha256 и не будет качать 7,7 ГБ.");
            }

            // 3. The build itself; 'y' answers its Continue? prompt.
            let _ = app.emit("build-state", serde_json::json!({ "phase": "build" }));
            run_step(
                &app,
                &distro,
                "cd /root/gbos-x86 && printf 'y\\n' | ./build.sh --standard 2>&1",
                None,
            )?;

            // 4. Locate the produced image through the \\wsl$ network share.
            emit_log(&app, "== Ищу готовый образ ==");
            let unc = format!(r"\\wsl$\{}\root\gbos-x86\dist", distro);
            let mut best: Option<(std::time::SystemTime, String)> = None;
            for entry in std::fs::read_dir(&unc).map_err(|e| format!("dist/ не найдена ({}): {}", unc, e))? {
                let entry = entry.map_err(|e| e.to_string())?;
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("gbOS86-") && name.ends_with(".img") {
                    let modified = entry.metadata().and_then(|m| m.modified()).unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    if best.as_ref().map_or(true, |(t, _)| modified > *t) {
                        best = Some((modified, format!(r"{}\{}", unc, name)));
                    }
                }
            }
            let image_path = best
                .map(|(_, p)| p)
                .ok_or("Сборка завершилась, но gbOS86-*.img в dist/ не найден")?;
            Ok(BuildResult { distro, image_path })
        })();

        match result {
            Ok(r) => {
                BUILD_ACTIVE.store(false, Ordering::Relaxed);
                let _ = app.emit("build-state", serde_json::json!({ "phase": "done", "image": r.image_path }));
            }
            Err(e) => {
                BUILD_ACTIVE.store(false, Ordering::Relaxed);
                let _ = app.emit("build-state", serde_json::json!({ "phase": "error", "error": e }));
            }
        }
    });
    Ok(())
}

#[tauri::command]
pub fn cancel_build() -> Result<(), String> {
    CANCELLED.store(true, Ordering::Relaxed);
    // Kill the running wsl.exe immediately — the flag alone only bites after
    // the next output line, which may never come during a silent docker phase.
    if let Ok(mut slot) = RUNNING_CHILD.lock() {
        if let Some(child) = slot.as_mut() {
            let _ = child.kill();
        }
    }
    Ok(())
}

// ---------- Settings (Gemini key etc.), stored in the app data dir ----------

fn settings_path(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("settings.json"))
}

#[tauri::command]
pub fn get_setting(app: tauri::AppHandle, key: String) -> Result<Option<String>, String> {
    let path = settings_path(&app)?;
    if !path.exists() {
        return Ok(None);
    }
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let map: std::collections::HashMap<String, String> =
        serde_json::from_str(&text).unwrap_or_default();
    Ok(map.get(&key).cloned())
}

#[tauri::command]
pub fn set_setting(app: tauri::AppHandle, key: String, value: String) -> Result<(), String> {
    let path = settings_path(&app)?;
    let map: std::collections::HashMap<String, String> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    let mut map = map;
    if value.is_empty() {
        map.remove(&key);
    } else {
        map.insert(key, value);
    }
    std::fs::write(&path, serde_json::to_vec(&map).unwrap()).map_err(|e| e.to_string())
}

// ---------- AI agent tool execution ----------

/// Patterns the agent must never run — protects Windows mounts and disks.
const AGENT_BLOCKLIST: &[&str] = &[
    "rm -rf /", "rm -rf /*", "rm -fr /", "mkfs", ":(){", "shutdown", "reboot ",
    "of=/dev/", "> /dev/sd", "/mnt/c", "/mnt/d", "chmod -R 777 /", "wipefs",
];

/// Run a shell command inside the distro as root, with a timeout; used by the
/// AI agent. Output (stdout+stderr) is returned as one string.
#[tauri::command]
pub fn agent_run(distro: Option<String>, script: String) -> Result<String, String> {
    for pat in AGENT_BLOCKLIST {
        if script.contains(pat) {
            return Err(format!("Команда заблокирована защитой (найдено «{}»).", pat));
        }
    }
    let distro = match distro {
        Some(d) if !d.trim().is_empty() => d,
        _ => pick_distro()?,
    };
    let mut child = Command::new("wsl")
        .args(["-d", &distro, "-u", "root", "--", "bash", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Не удалось запустить wsl.exe: {}", e))?;

    // Register the child so agent_stop() can kill it mid-flight, then take
    // the pipes for our reader threads.
    let mut stdout_pipe = child.stdout.take().expect("stdout piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr piped");
    *AGENT_CHILD.lock().unwrap() = Some(child);

    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let tx_out = tx.clone();
    std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout_pipe, &mut buf);
        let _ = tx_out.send(buf);
    });
    let tx_err = tx.clone();
    std::thread::spawn(move || {
        let mut buf = String::new();
        let _ = std::io::Read::read_to_string(&mut stderr_pipe, &mut buf);
        let _ = tx_err.send(buf);
    });

    const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
    let mut out = String::new();
    let deadline = std::time::Instant::now() + TIMEOUT;
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(chunk) => out.push_str(&chunk),
            Err(_) => {
                if let Ok(mut slot) = AGENT_CHILD.lock() {
                    if let Some(mut c) = slot.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
                return Err("Команда агента превысила лимит 180 секунд и была остановлена.".into());
            }
        }
    }
    let mut child = AGENT_CHILD.lock().unwrap().take().expect("child");
    let _ = child.wait();
    Ok(out)
}

/// Kill whatever agent command is currently running.
#[tauri::command]
pub fn agent_stop() -> Result<(), String> {
    if let Ok(mut slot) = AGENT_CHILD.lock() {
        if let Some(child) = slot.as_mut() {
            let _ = child.kill();
        }
    }
    Ok(())
}

#[tauri::command]
pub fn agent_read_file(path: String) -> Result<String, String> {
    std::fs::read_to_string(&path).map_err(|e| format!("Не удалось прочитать {}: {}", path, e))
}

#[tauri::command]
pub fn agent_write_file(path: String, content: String) -> Result<(), String> {
    if path.contains("/mnt/") {
        return Err("Запись в Windows-диски через /mnt заблокирована защитой.".into());
    }
    if let Some(parent) = std::path::Path::new(&path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    std::fs::write(&path, content).map_err(|e| format!("Не удалось записать {}: {}", path, e))
}

// ---------- Post-flash stick setup: the GBOS FAT volume ----------

#[derive(Serialize, Clone)]
pub struct StickVolume {
    pub letter: String,
    pub cfg_path: String,
    pub debug_logs: bool,
}

/// Find the flashed stick: a mounted volume labeled GBOS.
#[tauri::command]
pub fn find_gbos_stick() -> Result<Option<StickVolume>, String> {
    #[cfg(windows)]
    {
        for letter in b'C'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if let Some(label) = crate::win::volume_label(&root) {
                if label.eq_ignore_ascii_case("GBOS") {
                    let cfg_path = format!("{}gbos\\gbos.cfg", root);
                    let debug_logs = std::fs::read_to_string(&cfg_path)
                        .map(|t| t.lines().any(|l| l.trim_start().starts_with("DEBUG_LOGS=1")))
                        .unwrap_or(false);
                    return Ok(Some(StickVolume {
                        letter: format!("{}:", letter as char),
                        cfg_path,
                        debug_logs,
                    }));
                }
            }
        }
        Ok(None)
    }
    #[cfg(not(windows))]
    Err("Поддерживается только Windows".into())
}

/// Toggle DEBUG_LOGS in gbos/gbos.cfg on the stick (the debug-boot option).
#[tauri::command]
pub fn set_debug_logs(cfg_path: String, enabled: bool) -> Result<(), String> {
    let text = std::fs::read_to_string(&cfg_path).map_err(|e| format!("gbos.cfg не читается: {}", e))?;
    let value = if enabled { "1" } else { "0" };
    let mut replaced = false;
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with("DEBUG_LOGS=") {
            out.push(format!("DEBUG_LOGS={}", value));
            replaced = true;
        } else {
            out.push(line.to_string());
        }
    }
    if !replaced {
        out.push(format!("DEBUG_LOGS={}", value));
    }
    let mut data = out.join("\n");
    if !text.ends_with('\n') {
        data.push('\n');
    }
    std::fs::write(&cfg_path, data).map_err(|e| format!("gbos.cfg не записывается: {}", e))
}
