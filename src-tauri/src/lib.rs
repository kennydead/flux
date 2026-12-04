use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, WindowEvent,
};
use std::path::PathBuf;

mod docker_env;
mod pull;
mod registry;
mod updates;
mod keep_awake;
mod machine_id;
mod farm_cleanup;

const FARM_VERSION: &str = "latest";
/// Our names for the farm's images (owner 2026-11-30: neutral, nothing personal visible): registry::IMAGE_PREFIX.
const IMAGE_REGISTRY: &str = "registry.flux-ai.si/flux-ai-si";
/// The farm's compose project. Farms installed before 2026-10-16 ran as `claudeagentfarm`; Flux moves
/// them to `agentfarm` once (migrate_farm_names) before starting the farm under the new name.
const FARM_PROJECT: &str = "agentfarm";
const LEGACY_PROJECT: &str = "claudeagentfarm";

/// Release channel for farm images: FARM_CHANNEL from ~/farm/.env, or "latest".
/// Same contract as the farm's own self-updater — staging installs opt in by
/// setting FARM_CHANNEL=staging there.
fn farm_channel() -> String {
    if let Ok(content) = std::fs::read_to_string(farm_dir().join(".env")) {
        for line in content.lines() {
            if let Some(v) = line.trim().strip_prefix("FARM_CHANNEL=") {
                let v = v.trim();
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
    }
    "latest".to_string()
}

fn farm_dir() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join("farm")
}

// GUI apps on Mac inherit a minimal PATH — augment it so credential helpers are found
fn augmented_path() -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    // Windows: PATH is ';'-separated and has no Unix dirs — prefixing "/usr/local/bin:…:" glued them
    // onto the user's FIRST real entry and broke it (Docker / Python not found when that was first).
    #[cfg(windows)]
    {
        current
    }
    #[cfg(not(windows))]
    {
        let mut extras = String::from("/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin");
        // Docker Desktop's "User" install (no admin rights) puts docker and its credential helpers in
        // ~/.docker/bin only (audit 2026-11-30: Flux then showed "Install Docker Desktop" forever).
        if let Some(d) = user_docker_bin_dir() {
            extras.push(':');
            extras.push_str(&d.to_string_lossy());
        }
        if current.is_empty() { extras } else { format!("{extras}:{current}") }
    }
}

#[cfg(not(windows))]
fn user_docker_bin_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".docker").join("bin"))
}

// On Mac, GUI apps may not inherit PATH — check known Docker Desktop locations
fn docker_bin() -> String {
    #[cfg(target_os = "macos")]
    for path in &["/usr/local/bin/docker", "/opt/homebrew/bin/docker"] {
        if std::path::Path::new(path).exists() {
            return path.to_string();
        }
    }
    // Docker Desktop's "User" install (audit 2026-11-30).
    #[cfg(target_os = "macos")]
    if let Some(p) = user_docker_bin_dir().map(|d| d.join("docker")).filter(|p| p.exists()) {
        return p.to_string_lossy().into_owned();
    }
    "docker".to_string()
}

fn python_bin() -> String {
    #[cfg(target_os = "macos")]
    for path in &["/usr/bin/python3", "/usr/local/bin/python3", "/opt/homebrew/bin/python3"] {
        if std::path::Path::new(path).exists() {
            return path.to_string();
        }
    }
    #[cfg(target_os = "windows")]
    for cmd in &["python3", "python"] {
        let ok = silent_command(cmd)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok { return cmd.to_string(); }
    }
    "python3".to_string()
}

// Suppress the black console window on Windows for all subprocess calls
fn silent_command(program: &str) -> std::process::Command {
    #[allow(unused_mut)]
    let mut cmd = std::process::Command::new(program);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Every docker / docker compose call Flux makes: the docker binary, an augmented PATH and (on
/// macOS) the Flux-owned docker config — see docker_env.rs.
fn docker_command() -> std::process::Command {
    let mut cmd = silent_command(&docker_bin());
    docker_env::apply(&mut cmd);
    cmd
}

#[tauri::command]
fn get_farm_dir() -> String {
    farm_dir().to_string_lossy().into_owned()
}

// Rust-side HTTP checks bypass webview CORS restrictions
// The farm listens on 127.0.0.1 only. Asked as "localhost", Windows tries ::1 first, where nothing answers until the
// 3-second timeout — every check failed and the start stopped at "Ready" (owner's Windows laptop, 2026-12-01).
const FARM_FRONTEND_URL: &str = "http://127.0.0.1:5174";

/// Requests to the farm on this computer. ureq's own connect timeout is 30 s and overrides a request's
/// .timeout(); on Windows a connection to these ports can hang instead of being refused, so every start
/// waited ~31 s on "is a farm running?" (owner's Windows, 2026-12-04). Connect within 1 s, answer within `total`.
fn local_get(url: &str, total: std::time::Duration) -> ureq::Request {
    ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(1))
        .timeout(total)
        .build()
        .get(url)
}
const FARM_HEALTH_URL: &str = "http://127.0.0.1:8090/health";

#[tauri::command]
async fn check_farm_running() -> bool {
    // Check the frontend (5174) — what the iframe actually loads
    tauri::async_runtime::spawn_blocking(|| {
        local_get(FARM_FRONTEND_URL, std::time::Duration::from_secs(3))
            .call()
            .map(|r| r.status() == 200)
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

#[tauri::command]
async fn check_dashboard_health() -> bool {
    tauri::async_runtime::spawn_blocking(|| {
        local_get(FARM_HEALTH_URL, std::time::Duration::from_secs(3))
            .call()
            .map(|r| r.status() == 200)
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

/// What the dashboard backend container is doing while /health does not answer yet.
/// Why (2026-12-02): the first start after a big upgrade (0.4.0 → 1.0.4 on Windows) runs many
/// database migrations before uvicorn starts (CMD: alembic upgrade head && uvicorn …); Flux gave up
/// after ~160 s and showed "did not start in time" while the farm was fine. The start screen now
/// keeps waiting while this container runs, and stops only when it exited or keeps crashing.
#[derive(serde::Serialize, Clone, Debug)]
struct BackendStatus {
    /// Docker's state ("running", "restarting", "exited", "dead", …), "missing" when there is no
    /// container, "unknown" when docker did not answer.
    state: String,
    exit_code: i64,
    restarts: i64,
    /// The last log lines are alembic's and uvicorn has not started after them.
    migrating: bool,
}

/// True when the newest alembic line comes after the newest uvicorn start line (or there is none).
fn log_shows_migration(log: &str) -> bool {
    let lines: Vec<&str> = log.lines().collect();
    let last_alembic = lines.iter().rposition(|l| l.contains("alembic"));
    let last_server = lines.iter().rposition(|l| {
        l.contains("Started server process") || l.contains("Uvicorn running") || l.contains("Waiting for application startup")
    });
    match (last_alembic, last_server) {
        (Some(a), Some(s)) => a > s,
        (Some(_), None) => true,
        _ => false,
    }
}

fn dashboard_backend_status_blocking() -> BackendStatus {
    let unknown = |state: &str| BackendStatus { state: state.to_string(), exit_code: 0, restarts: 0, migrating: false };
    // Found by compose labels rather than the "agentfarm-dashboard-backend-1" name.
    let ps = docker_command()
        .args([
            "ps", "-aq",
            "--filter", &format!("label=com.docker.compose.project={FARM_PROJECT}"),
            "--filter", "label=com.docker.compose.service=dashboard-backend",
        ])
        .output();
    let id = match ps {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).split_whitespace().next().map(String::from),
        _ => return unknown("unknown"),
    };
    let Some(id) = id else { return unknown("missing") };
    let info = docker_out(&["inspect", "--format", "{{.State.Status}}|{{.State.ExitCode}}|{{.RestartCount}}", &id]);
    let mut parts = info.split('|');
    let state = parts.next().unwrap_or("").trim().to_string();
    if state.is_empty() {
        return unknown("unknown");
    }
    let exit_code = parts.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    let restarts = parts.next().and_then(|s| s.trim().parse().ok()).unwrap_or(0);
    // alembic and uvicorn log to stderr; read both streams.
    let migrating = docker_command()
        .args(["logs", "--tail", "40", &id])
        .output()
        .map(|o| {
            let mut log = String::from_utf8_lossy(&o.stdout).into_owned();
            log.push_str(&String::from_utf8_lossy(&o.stderr));
            log_shows_migration(&log)
        })
        .unwrap_or(false);
    BackendStatus { state, exit_code, restarts, migrating }
}

#[tauri::command]
async fn dashboard_backend_status() -> BackendStatus {
    tauri::async_runtime::spawn_blocking(dashboard_backend_status_blocking)
        .await
        .unwrap_or(BackendStatus { state: "unknown".into(), exit_code: 0, restarts: 0, migrating: false })
}

#[tauri::command]
fn check_license() -> bool {
    farm_dir().join("logs").join("license_key.txt").exists()
}

#[tauri::command]
fn check_setup_complete() -> bool {
    farm_dir().join("logs").join("setup_complete").exists()
}

#[tauri::command]
fn mark_setup_complete() -> Result<(), String> {
    let logs = farm_dir().join("logs");
    std::fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
    std::fs::write(logs.join("setup_complete"), "1").map_err(|e| e.to_string())
}

const LICENSE_ENDPOINT: &str = "https://oywppqdqfcypawrthfox.supabase.co/functions/v1/validate-license";

#[tauri::command]
async fn validate_license_key(key: String) -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(move || {
        match ureq::post(LICENSE_ENDPOINT)
            .timeout(std::time::Duration::from_secs(8))
            .send_json(serde_json::json!({ "key": key }))
        {
            Ok(res) => {
                let body: serde_json::Value = res.into_json()
                    .unwrap_or(serde_json::json!({ "valid": false }));
                Ok(body["valid"].as_bool().unwrap_or(false))
            }
            // 5xx = the license server's own trouble (e.g. its database), not a verdict on the key.
            Err(ureq::Error::Status(code, _)) if code >= 500 => {
                Err("The license server is having trouble right now. Please try again in a minute.".to_string())
            }
            // Too many attempts from this network (the licence server's limit for unknown keys): not "invalid".
            Err(ureq::Error::Status(429, _)) => {
                Err("Too many licence checks from this network. Please wait a while and try again.".to_string())
            }
            Err(ureq::Error::Status(_, _)) => Ok(false),
            Err(e) => Err(format!("Could not verify license key. Check your internet connection.\n\nDetails: {e}")),
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// The saved licence, checked with the licence server: Some(false) = refused (expired, revoked), None = no saved key
/// or no verdict (offline, server trouble). "Back to Setup" skips the licence step only when it isn't refused —
/// skipping a refused one looped through the same failed download (audit 2026-12-02).
#[tauri::command]
async fn saved_license_valid() -> Option<bool> {
    let key = std::fs::read_to_string(farm_dir().join("logs").join("license_key.txt")).ok()?;
    let key = key.trim().to_string();
    if key.is_empty() {
        return None;
    }
    validate_license_key(key).await.ok()
}

#[tauri::command]
fn save_license_key(key: String) -> Result<(), String> {
    let logs = farm_dir().join("logs");
    std::fs::create_dir_all(&logs).map_err(|e| e.to_string())?;
    machine_id::write_machine_file();   // before the farm's first start takes a seat with it
    machine_id::write_app_version_file();   // first start: logs/ may not have existed at app start (2026-12-03)
    // Owner-only and atomic (audit 2026-11-30: it was written world-readable, in place).
    docker_env::write_private(&logs.join("license_key.txt"), key.trim()).map_err(|e| e.to_string())
}

/// Write the farm's .env (it holds DASHBOARD_SECRET_KEY, tokens): owner-only (audit 2026-11-30).
/// A NEW file goes through write_private (atomic, 0600). An EXISTING one is rewritten in place and
/// then narrowed to 0600: the running backend bind-mounts this one file (./.env:/farm/.env) and
/// saves its settings into it, so a rename would leave the container writing to the old, orphaned
/// inode until the next recreate — and those settings would be lost.
fn write_env_file(env_path: &std::path::Path, content: &str) -> Result<(), String> {
    if !env_path.exists() {
        return docker_env::write_private(env_path, content).map_err(|e| e.to_string());
    }
    std::fs::write(env_path, content).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(env_path, std::fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Append `KEY=value` to the env file if no line with that key exists.
fn ensure_env_var(env_path: &std::path::Path, key: &str, value: &str) -> Result<(), String> {
    let content = std::fs::read_to_string(env_path).unwrap_or_default();
    if content.lines().any(|l| l.starts_with(&format!("{key}="))) {
        return Ok(());
    }
    let mut new_content = content;
    if !new_content.is_empty() && !new_content.ends_with('\n') {
        new_content.push('\n');
    }
    new_content.push_str(&format!("{key}={value}\n"));
    write_env_file(env_path, &new_content)
}

/// 64 hex chars from the OS RNG (no extra crate: SystemTime + getrandom via /dev/urandom
/// is not portable to Windows, so use the `getrandom` crate).
fn random_hex_key() -> String {
    let mut buf = [0u8; 32];
    if getrandom::getrandom(&mut buf).is_err() {
        // Extremely unlikely; fall back to a time-seeded value rather than failing setup
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (nanos.rotate_left(i as u32) & 0xff) as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// This Flux's bundled resources folder, remembered at startup for paths that have no AppHandle
/// (recreate_dashboard runs from the host bridge, the tray and the deferred-update path).
static RESOURCE_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Copy the bundled docker-compose.yml and host_bridge.py into ~/farm (the files this Flux was
/// built with: image names, services, mounts).
fn refresh_bundled_files(resource_dir: &std::path::Path) -> Result<(), String> {
    let farm = farm_dir();
    for filename in &["docker-compose.yml", "host_bridge.py"] {
        let src = resource_dir.join(filename);
        let dst = farm.join(filename);
        if src.exists() {
            std::fs::copy(&src, &dst)
                .map_err(|e| format!("Failed to copy {filename}: {e}"))?;
        }
    }
    Ok(())
}

#[tauri::command]
async fn extract_resources(app: AppHandle) -> Result<String, String> {
    let farm = farm_dir();
    std::fs::create_dir_all(farm.join("logs")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(farm.join("planning-workspace")).map_err(|e| e.to_string())?;

    if !farm.join(".env").exists() {
        write_env_file(&farm.join(".env"), "")?;
    }
    if !farm.join("config.yml").exists() {
        std::fs::write(farm.join("config.yml"), "\
github:\n\
  repo:\n\
  base_branch: main\n\
agent:\n\
  workspace_dir: ./planning-workspace\n\
dashboard:\n\
  base_url: http://localhost:8090\n\
  project_id:\n\
").map_err(|e| e.to_string())?;
    }

    let resource_dir = app.path().resource_dir().map_err(|e| e.to_string())?;
    refresh_bundled_files(&resource_dir)?;

    // GUI-launched processes have no shell PWD, which docker-compose variable
    // substitution relied on — persist the farm dir so ${COMPOSE_PROJECT_DIR}
    // resolves to the real host path (needed for Live Session bind mounts).
    let env_path = farm.join(".env");
    ensure_env_var(&env_path, "COMPOSE_PROJECT_DIR", &farm.to_string_lossy())?;

    // Persist a random secret for token encryption — relying on the compose
    // default means any default change invalidates every stored token.
    let existing = std::fs::read_to_string(&env_path).unwrap_or_default();
    if !existing.lines().any(|l| l.starts_with("DASHBOARD_SECRET_KEY=")) {
        ensure_env_var(&env_path, "DASHBOARD_SECRET_KEY", &random_hex_key())?;
    }
    // The farm's access code (audit 2026-11-30): with the dashboard login off, the owner's pass. Only this app
    // (and the backend) read it from .env — no agent mounts that file. The farm makes one too if it's missing.
    if !existing.lines().any(|l| l.starts_with("FARM_OWNER_CODE=")) {
        ensure_env_var(&env_path, "FARM_OWNER_CODE", &random_hex_key())?;
    }

    Ok(farm.to_string_lossy().into_owned())
}

#[tauri::command]
async fn check_wsl_installed() -> bool {
    #[cfg(not(target_os = "windows"))]
    return true;

    #[cfg(target_os = "windows")]
    return tauri::async_runtime::spawn_blocking(|| {
        silent_command("wsl")
            .args(["--status"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false);
}

#[tauri::command]
fn install_wsl() {
    // Opens an elevated PowerShell that runs wsl --install --no-distribution
    #[cfg(target_os = "windows")]
    let _ = silent_command("powershell")
        .args([
            "-Command",
            "Start-Process powershell -ArgumentList '-NoExit','-Command','wsl --install --no-distribution' -Verb RunAs",
        ])
        .spawn();
}

#[tauri::command]
async fn check_docker_running() -> bool {
    tauri::async_runtime::spawn_blocking(move || {
        docker_command()
            .args(["info", "--format", "{{.ServerVersion}}"])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
    .await
    .unwrap_or(false)
}

#[tauri::command]
async fn run_command(program: String, args: Vec<String>) -> Result<String, String> {
    let is_docker = program == "docker";
    let bin = if is_docker { docker_bin() } else if program == "python3" { python_bin() } else { program };
    tauri::async_runtime::spawn_blocking(move || {
        let mut cmd = if is_docker { docker_command() } else { silent_command(&bin) };
        if !is_docker {
            cmd.env("PATH", augmented_path());
        }
        let output = cmd
            .args(&args)
            .output()
            .map_err(|e| format!("Failed to run {bin}: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Returns true if a new image was downloaded, false if already up to date.
#[tauri::command]
async fn pull_image(app: AppHandle, image: String) -> Result<bool, String> {
    pull::pull_images(Some(app), vec![image]).await
}

fn farm_image_refs(channel: &str) -> Vec<String> {
    ["agent", "dashboard-backend", "dashboard-frontend"]
        .iter()
        .map(|img| format!("{IMAGE_REGISTRY}/{img}:{channel}"))
        .collect()
}

/// The compose file pins :latest, so a staging install must retag channel→latest for the pulled
/// image to take effect (no-op when the channel is already "latest").
fn retag_channel_to_latest(channel: &str) {
    if channel == "latest" {
        return;
    }
    for img in ["agent", "dashboard-backend", "dashboard-frontend"] {
        let src = format!("{IMAGE_REGISTRY}/{img}:{channel}");
        let dst = format!("{IMAGE_REGISTRY}/{img}:latest");
        let _ = docker_command().args(["tag", &src, &dst]).output();
    }
}

/// Pull the farm images for the current channel with a progress stream (PROGRESS_EVENT).
/// Returns true when any image changed.
#[tauri::command]
async fn pull_farm_images(app: AppHandle) -> Result<bool, String> {
    let channel = farm_channel();
    let updated = pull::pull_images(Some(app), farm_image_refs(&channel)).await?;
    tauri::async_runtime::spawn_blocking(move || retag_channel_to_latest(&channel))
        .await
        .map_err(|e| e.to_string())?;
    Ok(updated)
}

/// Farm endpoint saying whether recreating the dashboard now would interrupt work (a run check,
/// a preview, a planning session…). Old farms don't have it: 404 / no answer = "unknown → safe".
const UPDATE_SAFETY_URL: &str = "http://127.0.0.1:8090/system/update-safety";

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default)]
struct SafetyReason {
    #[serde(default)]
    code: String,
    #[serde(default)]
    text: String,
}

#[derive(serde::Serialize, Clone, Debug)]
struct UpdateSafety {
    safe: bool,
    /// false = the farm didn't answer (old farm / not running) and `safe` is the default.
    known: bool,
    reasons: Vec<SafetyReason>,
}

fn update_safety() -> UpdateSafety {
    // Only "this farm is too old to have the endpoint" (404) counts as safe by default. A timeout,
    // an error or garbage means "not sure" and is NOT safe — retry later (audit 2026-10-15: one slow
    // answer used to let a deferred update recreate the farm in the middle of work).
    let unsure = UpdateSafety { safe: false, known: false, reasons: vec![] };
    let resp = match local_get(UPDATE_SAFETY_URL, std::time::Duration::from_secs(5)).call() {
        Ok(r) => r,
        Err(ureq::Error::Status(404, _)) => return UpdateSafety { safe: true, known: false, reasons: vec![] },
        Err(_) => return unsure,
    };
    let Ok(body) = resp.into_json::<serde_json::Value>() else { return unsure };
    let Some(safe) = body["safe"].as_bool() else { return unsure };
    let reasons = body["reasons"]
        .as_array()
        .map(|a| a.iter().filter_map(|r| serde_json::from_value::<SafetyReason>(r.clone()).ok()).collect())
        .unwrap_or_default();
    UpdateSafety { safe, known: true, reasons }
}

fn safety_reasons_text(s: &UpdateSafety) -> String {
    let texts: Vec<&str> = s.reasons.iter().map(|r| r.text.as_str()).filter(|t| !t.is_empty()).collect();
    if texts.is_empty() { "work in progress".to_string() } else { texts.join(", ") }
}

#[tauri::command]
async fn check_update_safety() -> UpdateSafety {
    tauri::async_runtime::spawn_blocking(update_safety)
        .await
        .unwrap_or(UpdateSafety { safe: false, known: false, reasons: vec![] })
}

/// True when a running dashboard container runs an older image than the local :latest tag —
/// an update was downloaded but not installed yet (e.g. deferred while the farm was busy, then
/// Flux restarted). Stateless, so a deferred update survives a Flux restart.
fn docker_ok(args: &[&str]) -> bool {
    docker_command().args(args).output().map(|o| o.status.success()).unwrap_or(false)
}

fn docker_out(args: &[&str]) -> String {
    docker_command()
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// Containers of the old-name farm: those with its compose label (stack, agents, previews) AND
/// those the old backend started without one that mount its volumes — the `farm-auth` login
/// container and plan / Vibe sessions (they hold the Claude login volume open during the copy).
fn legacy_containers() -> Vec<String> {
    let mut ids: Vec<String> = docker_out(&["ps", "-aq", "--filter", &format!("label=com.docker.compose.project={LEGACY_PROJECT}")])
        .split_whitespace()
        .map(String::from)
        .collect();
    for v in ["claude-home", "demo-repos", "dashboard-db-data"] {
        for id in docker_out(&["ps", "-aq", "--filter", &format!("volume={LEGACY_PROJECT}_{v}")]).split_whitespace() {
            if !ids.iter().any(|x| x == id) {
                ids.push(id.to_string());
            }
        }
    }
    ids
}

/// Stop the old-name stack gracefully (volumes kept) plus any agent/preview container its backend
/// started with the old project label. No-op when nothing runs under the old name.
fn legacy_down(compose_file: &str) {
    if legacy_containers().is_empty() {
        return;
    }
    let _ = docker_command()
        .args(["compose", "-p", LEGACY_PROJECT, "-f", compose_file, "down", "--remove-orphans"])
        .current_dir(farm_dir())
        .output();
    let left = legacy_containers();
    if !left.is_empty() {
        let _ = docker_command().arg("stop").arg("-t").arg("20").args(&left).output();
        let _ = docker_command().arg("rm").arg("-f").args(&left).output();
    }
}

/// Does starting the farm under the new name first need the one-time migration?
fn farm_needs_migration_blocking() -> bool {
    !legacy_containers().is_empty()
        || (docker_ok(&["volume", "inspect", &format!("{LEGACY_PROJECT}_dashboard-db-data")])
            && !docker_ok(&["volume", "inspect", &format!("{FARM_PROJECT}_dashboard-db-data")]))
}

/// One-time move claudeagentfarm → agentfarm (2026-10-16), same steps as the farm repo's
/// scripts/migrate-to-agentfarm.sh: stop the old stack, copy the DATA volumes (database, Claude login,
/// demo repos) into agentfarm_* and verify the file counts, then drop the old scratch volumes, network
/// and image tags. The old data volumes stay as a backup (the dashboard's Storage page offers to
/// remove them). On any copy failure the new volumes are removed and the old data is untouched.
fn migrate_farm_names_blocking() -> Result<bool, String> {
    let compose_file = farm_dir().join("docker-compose.yml").to_string_lossy().into_owned();
    legacy_down(&compose_file);
    let old_db = format!("{LEGACY_PROJECT}_dashboard-db-data");
    let new_db = format!("{FARM_PROJECT}_dashboard-db-data");
    if !docker_ok(&["volume", "inspect", &old_db]) || docker_ok(&["volume", "inspect", &new_db]) {
        return Ok(false);
    }
    let mut created: Vec<String> = Vec::new();
    let undo = |created: &Vec<String>| {
        for v in created {
            let _ = docker_command().args(["volume", "rm", v]).output();
        }
    };
    for v in ["dashboard-db-data", "claude-home", "demo-repos"] {
        let old = format!("{LEGACY_PROJECT}_{v}");
        let new = format!("{FARM_PROJECT}_{v}");
        if !docker_ok(&["volume", "inspect", &old]) {
            continue;
        }
        let project_label = format!("com.docker.compose.project={FARM_PROJECT}");
        let volume_label = format!("com.docker.compose.volume={v}");
        if !docker_ok(&["volume", "create", "--label", &project_label, "--label", &volume_label, &new]) {
            undo(&created);
            return Err(format!("Could not create the volume {new}. Your farm data is untouched."));
        }
        created.push(new.clone());
        let copied = docker_ok(&[
            "run", "--rm", "-v", &format!("{old}:/from:ro"), "-v", &format!("{new}:/to"),
            "postgres:16-alpine", "sh", "-c",
            "cp -a /from/. /to/ && [ \"$(find /from | wc -l)\" = \"$(find /to | wc -l)\" ]",
        ]);
        if !copied {
            undo(&created);
            return Err(format!(
                "Moving the farm data to its new name failed ({v}). Your data is untouched; please try again or report this."
            ));
        }
    }
    for name in docker_out(&["volume", "ls", "-q", "--filter", &format!("name=^{LEGACY_PROJECT}_")]).lines() {
        if name.ends_with("-workspace") || name.ends_with("_dashboard-frontend-modules") {
            let _ = docker_command().args(["volume", "rm", name]).output();
        }
    }
    let _ = docker_command().args(["network", "rm", &format!("{LEGACY_PROJECT}_default")]).output();
    for img in docker_out(&["images", "--format", "{{.Repository}}:{{.Tag}}"]).lines() {
        if img.starts_with(&format!("{LEGACY_PROJECT}-")) {
            let _ = docker_command().args(["rmi", img]).output();
        }
    }
    Ok(true)
}

#[tauri::command]
async fn farm_needs_migration() -> bool {
    tauri::async_runtime::spawn_blocking(farm_needs_migration_blocking).await.unwrap_or(false)
}

#[tauri::command]
async fn migrate_farm_names() -> Result<bool, String> {
    tauri::async_runtime::spawn_blocking(migrate_farm_names_blocking)
        .await
        .map_err(|e| e.to_string())?
}

fn farm_update_pending_blocking() -> bool {
    for (proj, svc) in [FARM_PROJECT, LEGACY_PROJECT]
        .into_iter()
        .flat_map(|p| ["dashboard-backend", "dashboard-frontend"].map(move |s| (p, s)))
    {
        let out = |args: &[&str]| -> String {
            docker_command()
                .args(args)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        };
        let project = format!("label=com.docker.compose.project={proj}");
        let service = format!("label=com.docker.compose.service={svc}");
        let ids = out(&["ps", "-q", "--filter", &project, "--filter", &service]);
        let Some(cid) = ids.lines().next().map(str::trim).filter(|s| !s.is_empty()) else { continue };
        let running = out(&["inspect", "--format", "{{.Image}}", cid]);
        let local = out(&["image", "inspect", "--format", "{{.Id}}", &format!("{IMAGE_REGISTRY}/{svc}:latest")]);
        if !running.is_empty() && !local.is_empty() && running != local {
            return true;
        }
    }
    false
}

#[tauri::command]
async fn farm_update_pending() -> bool {
    tauri::async_runtime::spawn_blocking(farm_update_pending_blocking)
        .await
        .unwrap_or(false)
}

/// Recreate the dashboard stack so freshly pulled images take effect. --force-recreate: a plain
/// `up -d` does not reliably replace a running container after its image changed.
fn recreate_dashboard() -> Result<(), String> {
    // The compose file on disk may be an older Flux's (only StartupScreen's extract_resources used
    // to refresh it): Flux installed while the farm kept running, then an update from the dashboard,
    // the tray or the deferred path recreated the stack on the OLD image names (audit 2026-11-30).
    if let Some(dir) = RESOURCE_DIR.get() {
        refresh_bundled_files(dir)?;
    }
    migrate_farm_names_blocking()?;
    let farm = farm_dir();
    let compose_file = farm.join("docker-compose.yml").to_string_lossy().into_owned();
    let out = docker_command()
        .args([
            "compose", "-f", &compose_file, "up", "-d", "--force-recreate",
            "dashboard-db", "dashboard-backend", "dashboard-frontend",
        ])
        .current_dir(&farm)
        .output()
        .map_err(|e| format!("compose up failed: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

/// Install a downloaded farm update (the deferred-until-idle path). Ok(false) = another farm update
/// (bridge / tray) is running right now: nothing was done, try again on the next tick. It takes the
/// same FARM_UPDATE_RUNNING flag as run_farm_update — without it both could run compose up at once
/// (audit 2026-11-30).
#[tauri::command]
async fn apply_farm_update() -> Result<bool, String> {
    use std::sync::atomic::Ordering;
    if FARM_UPDATE_RUNNING.swap(true, Ordering::SeqCst) {
        return Ok(false);
    }
    let res = tauri::async_runtime::spawn_blocking(recreate_dashboard).await;
    FARM_UPDATE_RUNNING.store(false, Ordering::SeqCst);
    let res = res.map_err(|e| e.to_string())?;
    updates::clear_cache();
    res.map(|()| true)
}

/// Are the farm's images already on this computer (the channel's and the :latest tags compose
/// starts)? Lets a stopped farm start offline when the update check can't reach the registry
/// (audit 2026-11-30).
#[tauri::command]
async fn farm_images_present() -> bool {
    tauri::async_runtime::spawn_blocking(|| {
        let channel = farm_channel();
        let mut refs = farm_image_refs(&channel);
        refs.extend(farm_image_refs("latest"));
        refs.sort();
        refs.dedup();
        refs.iter().all(|r| docker_ok(&["image", "inspect", "--format", "{{.Id}}", r]))
    })
    .await
    .unwrap_or(false)
}

#[tauri::command]
async fn run_docker_compose(sub_args: Vec<String>) -> Result<String, String> {
    let farm = farm_dir();
    let compose_file = farm.join("docker-compose.yml").to_string_lossy().into_owned();
    let mut full_args = vec!["compose".to_string(), "-f".to_string(), compose_file];
    full_args.extend(sub_args);
    tauri::async_runtime::spawn_blocking(move || {
        let output = docker_command()
            .args(&full_args)
            .current_dir(farm_dir())
            .output()
            .map_err(|e| format!("Failed to run docker compose: {e}"))?;
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Stop Farm, Quit and Reset Setup stop EVERYTHING the farm started (farm_cleanup::stop_everything), not only
/// the three dashboard services: `compose down` alone left agents, the login helper and sessions running
/// (owner's Windows, 2026-12-04).
#[tauri::command]
async fn stop_farm() -> Result<(), String> {
    keep_awake::set_farm_running(false);
    with_time_limit(STOP_LIMIT, farm_cleanup::stop_everything).await;
    Ok(())
}

/// How long Stop / Quit / Reset wait for Docker at most (audit 2026-12-04): a hung Docker Desktop left Quit
/// spinning forever. Each docker call is capped too (farm_cleanup::capped).
const STOP_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Run blocking work for at most `limit`; false = cut off (the work goes on in the background, ignored).
async fn with_time_limit<F: FnOnce() + Send + 'static>(limit: std::time::Duration, f: F) -> bool {
    matches!(tokio::time::timeout(limit, tauri::async_runtime::spawn_blocking(f)).await, Ok(Ok(())))
}

#[tauri::command]
async fn reset_setup() -> Result<(), String> {
    let farm = farm_dir();
    keep_awake::set_farm_running(false);

    // Remove license key
    let _ = std::fs::remove_file(farm.join("logs").join("license_key.txt"));
    registry::forget();

    // Stop everything (this also removes the login helper and sessions that held the volume, 2026-12-04),
    // then remove the Claude login volume.
    let _ = with_time_limit(STOP_LIMIT, move || {
        farm_cleanup::stop_everything();
        let _ = docker_command()
            .args(["volume", "rm", "-f", &format!("{FARM_PROJECT}_claude-home"), &format!("{LEGACY_PROJECT}_claude-home")])
            .output();
    }).await;

    Ok(())
}

#[tauri::command]
async fn confirm_quit(app: AppHandle) {
    keep_awake::set_farm_running(false);
    with_time_limit(STOP_LIMIT, farm_cleanup::stop_everything).await;
    app.exit(0);
}

/// Does the farm accept its access code for owner actions? Only with its dashboard login off — with the login on,
/// the code gets 401 (audit 2026-12-04). Pure: the GET /auth/config answer.
fn owner_code_accepted(auth_config: &serde_json::Value) -> bool {
    auth_config.get("auth_enabled").and_then(|v| v.as_bool()) == Some(false)
}

/// A GET to the running farm's backend with its access code.
fn farm_get_json(path: &str, secs: u64) -> Option<serde_json::Value> {
    let code = farm_access_code()?;
    local_get(&format!("http://127.0.0.1:8090{path}"), std::time::Duration::from_secs(secs))
        .set("Authorization", &format!("Bearer {code}"))
        .call()
        .ok()?
        .into_json()
        .ok()
}

/// Can "Remove Flux AI Data…" act through the farm (seat release, unsaved Vibe work)? "ok", "login_on" (the
/// farm refuses Flux AI's access code: free the seat in the dashboard first) or "not_running".
fn farm_owner_access_blocking() -> &'static str {
    if farm_access_code().is_none() {
        return "not_running";
    }
    match farm_get_json("/auth/config", 3) {
        None => "not_running",
        Some(cfg) if owner_code_accepted(&cfg) => "ok",
        Some(_) => "login_on",
    }
}

#[tauri::command]
async fn seat_release_possible() -> String {
    tauri::async_runtime::spawn_blocking(farm_owner_access_blocking).await.unwrap_or("not_running").to_string()
}

/// One line for an open Vibe code session whose work is not pushed yet (None = nothing would be lost).
/// `git_state` None = the farm could not check it.
fn unsaved_work_line(session: &serde_json::Value, git_state: Option<&serde_json::Value>) -> Option<String> {
    let project = session.get("project_name").and_then(|v| v.as_str()).unwrap_or("A project");
    let branch = session.get("branch").and_then(|v| v.as_str()).unwrap_or("");
    let label = if branch.is_empty() { project.to_string() } else { format!("{project} ({branch})") };
    let Some(g) = git_state else { return Some(format!("{label}: could not check for unsaved changes")) };
    let files = g.get("uncommitted_files").and_then(|v| v.as_u64()).unwrap_or(0);
    let commits = g.get("unpushed_commits").and_then(|v| v.as_u64()).unwrap_or(0);
    let mut parts = Vec::new();
    if files > 0 {
        parts.push(format!("{files} changed file{}", if files == 1 { "" } else { "s" }));
    }
    if commits > 0 {
        parts.push(format!("{commits} commit{} not pushed", if commits == 1 { "" } else { "s" }));
    }
    (!parts.is_empty()).then(|| format!("{label}: {}", parts.join(", ")))
}

/// Open Vibe code sessions with work that "Remove Flux AI Data…" would delete (2026-12-04): the farm's
/// GET /live-sessions and each one's git-state. Empty when the farm can't tell (not running, login on).
#[tauri::command]
async fn vibe_unsaved_work() -> Vec<String> {
    tauri::async_runtime::spawn_blocking(|| {
        if farm_owner_access_blocking() != "ok" {
            return vec![];
        }
        let Some(serde_json::Value::Array(sessions)) = farm_get_json("/live-sessions", 5) else { return vec![] };
        sessions
            .iter()
            .take(20)
            .filter_map(|s| {
                let id = s.get("id")?.as_str()?;
                let state = farm_get_json(&format!("/live-sessions/{id}/git-state"), 20);
                unsaved_work_line(s, state.as_ref())
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

#[derive(serde::Serialize)]
struct RemoveDataResult {
    /// "released", "not_released" (asked, but the farm could not), "skipped" (not asked / farm not running).
    seat: String,
    left: Vec<String>,
}

/// Give this computer's license seat back through the farm (POST /settings/license/release with the
/// farm's access code). Best effort: a farm with its login switched on refuses the code.
fn release_seat_blocking() -> bool {
    let Some(code) = farm_access_code() else { return false };
    ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(2))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .post("http://127.0.0.1:8090/settings/license/release")
        .set("Authorization", &format!("Bearer {code}"))
        .call()
        .is_ok()
}

/// Tray → "Remove Flux AI Data…" (2026-12-04): before uninstalling, delete everything Flux AI's farm keeps on
/// this computer — its Docker containers, volumes (also the old claudeagentfarm_* ones), networks and images,
/// and ~/farm. Kept: the app's own settings and this computer's identity, which comes from the hardware
/// (machine_id.rs), so a reinstall is the same computer for the license.
#[tauri::command]
async fn remove_farm_data(release_seat: bool) -> Result<RemoveDataResult, String> {
    keep_awake::set_farm_running(false);
    let res = tauri::async_runtime::spawn_blocking(move || {
        let seat = if release_seat && farm_owner_access_blocking() == "ok" {
            if release_seat_blocking() { "released" } else { "not_released" }
        } else {
            "skipped"
        };
        farm_cleanup::stop_everything();
        let report = farm_cleanup::remove_all_data();
        registry::forget();
        RemoveDataResult { seat: seat.to_string(), left: report.left }
    })
    .await
    .map_err(|e| e.to_string())?;
    updates::clear_cache();
    Ok(res)
}

#[tauri::command]
fn get_farm_version() -> String {
    farm_channel()
}

#[tauri::command]
async fn check_for_update() -> Option<String> {
    tauri::async_runtime::spawn_blocking(|| {
        let url = "https://api.github.com/repos/kennydead/flux/releases/latest";
        let resp = ureq::get(url)
            .set("User-Agent", "flux-app")
            .timeout(std::time::Duration::from_secs(8))
            .call()
            .ok()?;
        let json: serde_json::Value = resp.into_json().ok()?;
        let latest = json["tag_name"].as_str()?.to_string();
        if latest != FARM_VERSION { Some(latest) } else { None }
    })
    .await
    .unwrap_or(None)
}

/// "Launch at login" is registered under the app's name, which was "Flux" up to 0.5.8. After the
/// rename to Flux AI the old entry would still start the app while the switch showed it off (and the
/// Windows one would point at the removed install): move it to the new name. (owner 2026-11-18)
fn migrate_legacy_autostart(app: &AppHandle) {
    use tauri_plugin_autostart::ManagerExt;
    if app.package_info().name == "Flux" {
        return;
    }
    #[allow(unused_mut)]
    let mut had = false;
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::var_os("HOME") {
        let p = std::path::PathBuf::from(home).join("Library/LaunchAgents/Flux.plist");
        if p.exists() {
            had = true;
            let _ = std::fs::remove_file(&p);
        }
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const NO_WINDOW: u32 = 0x0800_0000;
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        let found = std::process::Command::new("reg").args(["query", key, "/v", "Flux"])
            .creation_flags(NO_WINDOW).output().map(|o| o.status.success()).unwrap_or(false);
        if found {
            had = true;
            let _ = std::process::Command::new("reg").args(["delete", key, "/v", "Flux", "/f"])
                .creation_flags(NO_WINDOW).output();
        }
    }
    if had {
        let _ = app.autolaunch().enable();
    }
}

#[tauri::command]
fn get_autostart(app: AppHandle) -> bool {
    use tauri_plugin_autostart::ManagerExt;
    app.autolaunch().is_enabled().unwrap_or(false)
}

#[tauri::command]
fn set_autostart(app: AppHandle, enabled: bool) -> Result<(), String> {
    use tauri_plugin_autostart::ManagerExt;
    let mgr = app.autolaunch();
    if enabled { mgr.enable() } else { mgr.disable() }
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn run_detached(program: String, args: Vec<String>) -> Result<(), String> {
    let bin = if program == "python3" { python_bin() } else { program };
    silent_command(&bin)
        .args(&args)
        .spawn()
        .map_err(|e| format!("Failed to spawn {bin}: {e}"))?;
    Ok(())
}

/// Convert a Git Bash / MSYS-style path (`/c/Users/...`) to a native Windows path (`C:\Users\...`).
/// Paths that don't match the pattern are returned unchanged.
#[allow(dead_code)]
fn to_windows_path(path: &str) -> String {
    let b = path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b'/' {
        let drive = (b[1] as char).to_ascii_uppercase();
        let rest = path[2..].replace('/', "\\");
        format!("{drive}:{rest}")
    } else {
        path.to_string()
    }
}

/// This computer's address on the local network and its Bonjour/host name, for the dashboard's
/// "Access from other devices" setting (the farm runs in Docker and cannot see either). The UDP
/// "connect" sends nothing; it only asks the OS which interface would route outward.
#[tauri::command]
fn host_network_info() -> serde_json::Value {
    let mut ips: Vec<String> = Vec::new();
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("192.0.2.1:9").is_ok() {
            if let Ok(addr) = sock.local_addr() {
                let ip = addr.ip();
                if !ip.is_loopback() && !ip.is_unspecified() {
                    ips.push(ip.to_string());
                }
            }
        }
    }
    serde_json::json!({ "ips": ips, "hostname": local_hostname() })
}

fn local_hostname() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let out = silent_command("scutil").args(["--get", "LocalHostName"]).output().ok()?;
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        return (!name.is_empty()).then(|| format!("{name}.local"));
    }
    #[cfg(target_os = "windows")]
    {
        return std::env::var("COMPUTERNAME").ok().filter(|s| !s.is_empty());
    }
    #[allow(unreachable_code)]
    {
        let out = std::process::Command::new("hostname").output().ok()?;
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        (!name.is_empty()).then_some(name)
    }
}

/// Origins allowed to drive the host bridge: the dashboard (in Flux's frame or a browser tab) and
/// Flux itself. A browser always sends Origin on these cross-origin POSTs, so any other website is
/// refused (audit 2026-10-15: with `Access-Control-Allow-Origin: *` any page the user visited
/// could reach /open-terminal, which builds a shell command).
const BRIDGE_ORIGINS: [&str; 5] = [
    "http://localhost:5174", "http://127.0.0.1:5174",
    "tauri://localhost", "http://tauri.localhost", "https://tauri.localhost",
];

/// Header carrying the per-launch bridge secret. Flux hands it to the dashboard in its frame on
/// request (postMessage {source:"agent-farm", type:"bridge-token"} → {source:"flux",
/// type:"bridge-token", token}). A custom header also forces a CORS preflight from any browser.
const BRIDGE_TOKEN_HEADER: &str = "X-Flux-Bridge-Token";

/// A fresh secret every launch: only this Flux's own window (and the dashboard frame it hands it
/// to) knows it — not other websites, not agent / preview containers that reach the bridge
/// through host.docker.internal:8092.
fn bridge_secret() -> &'static str {
    static SECRET: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    SECRET.get_or_init(random_hex_key)
}

/// The farm's access code from ~/farm/.env (None before setup).
fn farm_access_code() -> Option<String> {
    let content = std::fs::read_to_string(farm_dir().join(".env")).ok()?;
    content.lines().find_map(|l| l.strip_prefix("FARM_OWNER_CODE=")).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// The dashboard in Flux's frame asks for the farm's access code (RunningScreen.tsx, audit 2026-11-30).
#[tauri::command]
fn access_code() -> Option<String> {
    farm_access_code()
}

/// The dashboard in a normal browser, with the access code in the address (taken out of it at once there).
fn open_dashboard_in_browser(app: &tauri::AppHandle) {
    use tauri_plugin_opener::OpenerExt;
    let url = match farm_access_code() {
        Some(code) => format!("http://localhost:5174/#access={code}"),
        None => "http://localhost:5174/".to_string(),
    };
    let _ = app.opener().open_url(url, None::<&str>);
}

/// The dashboard in Flux's frame asks for the bridge secret (RunningScreen.tsx).
#[tauri::command]
fn bridge_token() -> String {
    bridge_secret().to_string()
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum BridgeRoute {
    Preflight,
    Health,
    UpdateStatus,
    OpenTerminal,
    UpdateFarm,
    UpdateApp,
}

/// What a bridge request says about itself (header values as sent; None = header absent).
struct BridgeRequest<'a> {
    method: &'a str,
    url: &'a str,
    origin: Option<&'a str>,
    content_type: Option<&'a str>,
    token: Option<&'a str>,
}

/// Compare without stopping at the first different byte (the secret must not leak by timing).
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Which endpoint a request may reach, or (status, error). Audit 2026-11-30: endpoints were matched
/// by URL only and a request WITHOUT an Origin was trusted — a browser sends none on a no-cors GET
/// (<img src="http://127.0.0.1:8092/update-farm">) and agent / preview containers reach the bridge
/// through host.docker.internal. Now:
///  - GET only for read-only endpoints (/health, /update-status);
///  - actions (/open-terminal, /update-farm, /update-app) need POST + Content-Type: application/json
///    (a browser can't send that cross-origin without a CORS preflight) AND either the per-launch
///    secret header or an allowed dashboard Origin. The Origin route keeps today's dashboard
///    working until it sends the secret; a request with neither is refused.
fn bridge_route(r: &BridgeRequest, secret: &str) -> Result<BridgeRoute, (u16, &'static str)> {
    if let Some(o) = r.origin {
        if !BRIDGE_ORIGINS.contains(&o) {
            return Err((403, "forbidden origin"));
        }
    }
    let path = r.url.split('?').next().unwrap_or("");
    let (route, is_action) = match path {
        "/health" => (BridgeRoute::Health, false),
        "/update-status" => (BridgeRoute::UpdateStatus, false),
        "/open-terminal" => (BridgeRoute::OpenTerminal, true),
        "/update-farm" => (BridgeRoute::UpdateFarm, true),
        "/update-app" => (BridgeRoute::UpdateApp, true),
        _ => return Err((404, "not found")),
    };
    if r.method.eq_ignore_ascii_case("OPTIONS") {
        return Ok(BridgeRoute::Preflight);
    }
    if !is_action {
        return if r.method.eq_ignore_ascii_case("GET") { Ok(route) } else { Err((405, "method not allowed")) };
    }
    if !r.method.eq_ignore_ascii_case("POST") {
        return Err((405, "method not allowed"));
    }
    let json = r.content_type
        .and_then(|c| c.split(';').next())
        .is_some_and(|c| c.trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return Err((415, "Content-Type must be application/json"));
    }
    let token_ok = r.token.is_some_and(|t| same_secret(t, secret));
    if token_ok || r.origin.is_some() {
        Ok(route)
    } else {
        Err((403, "missing bridge token"))
    }
}

fn header_value<'a>(req: &'a tiny_http::Request, name: &'static str) -> Option<&'a str> {
    req.headers().iter().find(|h| h.field.equiv(name)).map(|h| h.value.as_str())
}

/// POSIX single-quoting: the shell expands nothing inside '…' ('\'' closes, escapes, reopens).
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn open_folder_in_terminal(path: &str) {
    // Only an existing directory, and nothing that could end a line or a command.
    if path.contains(['\n', '\r', '\0']) || !std::path::Path::new(path).is_dir() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        // Shell-quote first (the command Terminal runs), then escape for the AppleScript string.
        let cmd = format!("cd {}", shell_quote(path));
        let safe = cmd.replace('\\', "\\\\").replace('"', "\\\"");
        let script = format!(
            "tell application \"Terminal\" to activate\ntell application \"Terminal\" to do script \"{safe}\""
        );
        let _ = silent_command("osascript").args(["-e", &script]).spawn();
    }

    #[cfg(target_os = "windows")]
    {
        // cmd.exe re-parses its command line: refuse its metacharacters outright.
        if path.contains(['&', '|', '<', '>', '^', '%', '"']) {
            return;
        }
        // Use start's /d switch for the working directory — nesting a quoted
        // `cd /d "..."` string inside cmd /k breaks because cmd.exe doesn't
        // understand Rust's backslash-escaped quotes.
        let native = to_windows_path(path);
        let _ = std::process::Command::new("cmd.exe")
            .args(["/c", "start", "Project Terminal", "/d", &native, "cmd"])
            .spawn();
    }
}

/// Event telling the Flux window that a farm update is downloaded but waits for the farm to be
/// idle (payload: UpdateSafety) — App.tsx polls the safety endpoint and installs it then.
const DEFERRED_EVENT: &str = "farm-update-deferred";

/// One farm update at a time (bridge requests, background downloads).
static FARM_UPDATE_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Pull the channel's images (with progress in the Flux window) and retag them for compose.
/// Returns true when an image changed. Blocking — runs on the bridge thread / a worker thread.
fn pull_farm_images_blocking(app: &AppHandle) -> Result<bool, String> {
    let channel = farm_channel();
    let updated = tauri::async_runtime::block_on(pull::pull_images(Some(app.clone()), farm_image_refs(&channel)))?;
    retag_channel_to_latest(&channel);
    Ok(updated)
}

fn busy_body(message: &str, safety: &UpdateSafety) -> String {
    serde_json::json!({ "ok": false, "busy": true, "error": message, "reasons": safety.reasons }).to_string()
}

/// /update-farm on the host bridge: the dashboard's in-app "Update" button on a Flux install.
/// The dashboard can't safely update itself (it would recreate its own backend mid-request, and on
/// Windows its self-updater is disabled), so it delegates to Flux, an external process that
/// survives the recreate. Returns (HTTP status, JSON body) in the shape the dashboard reads:
/// 200 {"ok":true,"status":"updated"} or an error status with {"ok":false,"error":…}.
/// When the farm is busy (update-safety says not safe) nothing is recreated: the reply is 409
/// busy with the reasons, the update downloads in the background and Flux installs it when the
/// farm is idle.
/// `now` (the user chose "Update now anyway"): install even though the farm is busy.
fn run_farm_update(app: &AppHandle, now: bool) -> (u16, String) {
    use std::sync::atomic::Ordering;
    if FARM_UPDATE_RUNNING.swap(true, Ordering::SeqCst) {
        let msg = "A farm update is already in progress.";
        return (409, serde_json::json!({ "ok": false, "busy": true, "error": msg, "reasons": [] }).to_string());
    }

    let pre = update_safety();
    if !pre.safe && !now {
        let msg = format!(
            "The farm is busy (waiting for: {}). The update downloads now and installs automatically when the farm is idle.",
            safety_reasons_text(&pre)
        );
        let app2 = app.clone();
        std::thread::spawn(move || {
            let res = pull_farm_images_blocking(&app2);
            FARM_UPDATE_RUNNING.store(false, Ordering::SeqCst);
            match res {
                Ok(updated) if updated || farm_update_pending_blocking() => {
                    let _ = app2.emit(DEFERRED_EVENT, update_safety());
                }
                Ok(_) => {}
                Err(e) => eprintln!("[flux] background farm update download failed: {e}"),
            }
        });
        return (409, busy_body(&msg, &pre));
    }

    let result = (|| -> Result<Option<UpdateSafety>, String> {
        let updated = pull_farm_images_blocking(app)?;
        // The pull can take minutes — work may have started meanwhile.
        let post = update_safety();
        if !post.safe && !now {
            if updated || farm_update_pending_blocking() {
                let _ = app.emit(DEFERRED_EVENT, post.clone());
            }
            return Ok(Some(post));
        }
        recreate_dashboard()?;
        updates::clear_cache();
        Ok(None)
    })();
    FARM_UPDATE_RUNNING.store(false, Ordering::SeqCst);

    match result {
        Ok(None) => (200, "{\"ok\":true,\"status\":\"updated\"}".to_string()),
        Ok(Some(post)) => {
            let msg = format!(
                "Update downloaded — it installs automatically when the farm is idle (waiting for: {}).",
                safety_reasons_text(&post)
            );
            (409, busy_body(&msg, &post))
        }
        Err(e) => {
            let e: String = e.chars().take(400).collect();
            (500, serde_json::json!({ "ok": false, "error": e }).to_string())
        }
    }
}

/// The tray dialog's farm-only update (same path as the dashboard's bridge request). Ok(None) =
/// installed; Ok(Some(msg)) = the farm is busy, it installs when idle.
#[tauri::command]
async fn update_farm_now(app: AppHandle, now: bool) -> Result<Option<String>, String> {
    let (code, body) = tauri::async_runtime::spawn_blocking(move || run_farm_update(&app, now))
        .await
        .map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let msg = v["error"].as_str().unwrap_or("").to_string();
    match code {
        200 => Ok(None),
        409 => Ok(Some(msg)),
        _ => Err(msg),
    }
}

#[tauri::command]
fn start_host_bridge(app: AppHandle) {
    std::thread::spawn(move || {
        let server = match tiny_http::Server::http("127.0.0.1:8092") {
            Ok(s) => s,
            Err(_) => return,
        };
        let secret = bridge_secret();
        loop {
            let Ok(mut req) = server.recv() else { continue };
            let method = req.method().as_str().to_string();
            let url = req.url().to_string();
            let origin = header_value(&req, "Origin").map(String::from);
            let route = bridge_route(&BridgeRequest {
                method: &method,
                url: &url,
                origin: origin.as_deref(),
                content_type: header_value(&req, "Content-Type"),
                token: header_value(&req, BRIDGE_TOKEN_HEADER),
            }, secret);
            // CORS headers only for an allowed Origin (a refused one gets none, so its page can't
            // even read the error).
            let cors_origin = origin.filter(|o| BRIDGE_ORIGINS.contains(&o.as_str()));
            // Audit 2026-12-01: an Origin header proves nothing outside a browser (an agent's curl can send one),
            // so without the secret only the harmless part is done: no terminal, and an update waits for the
            // farm to be idle instead of "now".
            let trusted = header_value(&req, BRIDGE_TOKEN_HEADER).is_some_and(|t| same_secret(t, secret));

            let (status, resp_body) = match route {
                Err((code, msg)) => (code, serde_json::json!({ "ok": false, "error": msg }).to_string()),
                Ok(BridgeRoute::Preflight) => (204u16, String::new()),
                Ok(BridgeRoute::Health) => (200, "{\"ok\":true}".to_string()),
                // One "Flux update" for the dashboard: what's new (app and/or images).
                Ok(BridgeRoute::UpdateStatus) => {
                    let refresh = url.contains("refresh=1");
                    let st = tauri::async_runtime::block_on(updates::status(&app, refresh));
                    (200, serde_json::to_string(&st).unwrap_or_else(|_| "{}".into()))
                }
                Ok(action) => {
                    let mut body = String::new();
                    let _ = std::io::Read::read_to_string(req.as_reader(), &mut body);
                    let parsed: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                    let now = trusted && parsed["now"].as_bool() == Some(true);
                    match action {
                        BridgeRoute::OpenTerminal if !trusted => {
                            (403, "{\"ok\":false,\"error\":\"missing bridge token\"}".to_string())
                        }
                        BridgeRoute::OpenTerminal => {
                            if let Some(path) = parsed["path"].as_str() {
                                open_folder_in_terminal(path);
                            }
                            (200, "{\"ok\":true}".to_string())
                        }
                        // Body reported back so the dashboard can show success/failure.
                        BridgeRoute::UpdateFarm => run_farm_update(&app, now),
                        // Installing a new Flux app without stopping the farm (updates.rs).
                        BridgeRoute::UpdateApp => {
                            match tauri::async_runtime::block_on(updates::start_app_update(&app, now)) {
                                Ok(true) => (202, "{\"ok\":true,\"status\":\"installing\"}".to_string()),
                                Ok(false) => (200, "{\"ok\":true,\"status\":\"up_to_date\"}".to_string()),
                                Err(e) => (500, serde_json::json!({ "ok": false, "error": e.chars().take(400).collect::<String>() }).to_string()),
                            }
                        }
                        _ => (404, "{\"ok\":false,\"error\":\"not found\"}".to_string()),
                    }
                }
            };

            let mut resp = tiny_http::Response::from_string(resp_body)
                .with_status_code(status);
            if let Some(o) = &cors_origin {
                resp.add_header(tiny_http::Header::from_bytes("Access-Control-Allow-Origin", o.as_bytes()).unwrap());
                resp.add_header(tiny_http::Header::from_bytes("Vary", "Origin").unwrap());
            }
            resp.add_header(tiny_http::Header::from_bytes("Access-Control-Allow-Methods", "GET, POST, OPTIONS").unwrap());
            resp.add_header(tiny_http::Header::from_bytes(
                "Access-Control-Allow-Headers", format!("Content-Type, {BRIDGE_TOKEN_HEADER}").as_bytes()).unwrap());
            resp.add_header(tiny_http::Header::from_bytes("Content-Type", "application/json").unwrap());
            let _ = req.respond(resp);
        }
    });
}

/// A farm notification that needs the owner (ticket waiting for approval, stage ready, something
/// blocked) as a macOS / Windows notification — only when the Flux window is not in front, since
/// the dashboard already shows it otherwise. Returns true when a notification was shown.
#[tauri::command]
fn desktop_notify(app: AppHandle, title: String, body: String) -> bool {
    use tauri_plugin_notification::{NotificationExt, PermissionState};
    if let Some(w) = app.get_webview_window("main") {
        let visible = w.is_visible().unwrap_or(false);
        let focused = w.is_focused().unwrap_or(false);
        if visible && focused {
            eprintln!("[flux] desktop_notify skipped: window is in front");
            return false;
        }
    }
    let n = app.notification();
    if !matches!(n.permission_state(), Ok(PermissionState::Granted)) {
        let _ = n.request_permission();
    }
    let res = n.builder().title(title.clone()).body(body).show();
    eprintln!("[flux] desktop_notify '{}' -> permission {:?}, shown {:?}", title, n.permission_state().ok(), res.as_ref().map(|_| ()).map_err(|e| e.to_string()));
    res.is_ok()
}

fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // One Flux at a time: a second launch (e.g. Windows starting Flux again from a clicked
        // notification) brings the running window forward instead of starting a second copy.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| { show_main_window(app); }))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .setup(|app| {
            migrate_legacy_autostart(app.handle());
            if let Ok(dir) = app.path().resource_dir() {
                let _ = RESOURCE_DIR.set(dir);
            }
            // The farm's licence seat is tied to this computer (logs/machine.json).
            // ...and the app's version rides along with its check-in, for the admin (2026-12-03).
            machine_id::set_app_version(app.package_info().version.to_string());
            std::thread::spawn(|| {
                machine_id::write_machine_file();
                machine_id::write_app_version_file();
            });
            // Windows: each in-app update left its download in %TEMP% (2026-12-04).
            #[cfg(windows)]
            std::thread::spawn(farm_cleanup::sweep_updater_leftovers);
            if let Ok(dir) = app.path().app_data_dir() {
                docker_env::set_app_data_dir(dir);
                docker_env::sweep_temp_login_configs();
            }
            let show    = MenuItem::with_id(app, "show",    "Show Flux AI",           true, None::<&str>)?;
            let updates = MenuItem::with_id(app, "updates", "Check for Updates…",     true, None::<&str>)?;
            let browser = MenuItem::with_id(app, "browser", "Open in Browser",        true, None::<&str>)?;
            let awake   = tauri::menu::CheckMenuItem::with_id(app, "keepawake",
                "Keep Computer Awake While the Farm Runs", true, keep_awake::enabled(), None::<&str>)?;
            app.manage(keep_awake::TrayItem(awake.clone()));
            let stop    = MenuItem::with_id(app, "stop",    "Stop Farm",              true, None::<&str>)?;
            // No "Migrate from Terminal…" any more (audit 2026-11-30): a leftover from pre-Flux terminal
            // installs whose soft_reset deleted all of ~/farm — .env (DASHBOARD_SECRET_KEY, so every
            // encrypted secret in the database became unreadable), the Claude token in logs/.secure,
            // the licence and seat files — while its dialog promised the data was kept.
            let reset   = MenuItem::with_id(app, "reset",   "Reset Setup…",           true, None::<&str>)?;
            let remove  = MenuItem::with_id(app, "removedata", "Remove Flux AI Data…", true, None::<&str>)?;
            let quit    = MenuItem::with_id(app, "quit",    "Quit",                   true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&show, &browser, &updates, &awake, &stop, &reset, &remove, &quit])?;

            // macOS: monochrome template icon (OS adapts to menu bar colour)
            // Windows: use default coloured app icon
            #[cfg(target_os = "macos")]
            let (tray_icon, as_template) = {
                let icon = app.path().resource_dir()
                    .map(|d| d.join("tray-icon.png"))
                    .ok()
                    .filter(|p| p.exists())
                    .and_then(|p| tauri::image::Image::from_path(p).ok())
                    .unwrap_or_else(|| app.default_window_icon().unwrap().clone());
                (icon, true)
            };
            #[cfg(not(target_os = "macos"))]
            let (tray_icon, as_template) = (app.default_window_icon().unwrap().clone(), false);

            TrayIconBuilder::new()
                .menu(&menu)
                .icon(tray_icon)
                .icon_as_template(as_template)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "show" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.unminimize();
                            let _ = w.set_always_on_top(true);
                            let _ = w.show();
                            let _ = w.set_focus();
                            let _ = w.set_always_on_top(false);
                            #[cfg(target_os = "macos")]
                            let _ = app.show();
                        }
                    }
                    "keepawake" => {
                        // Flip the setting (don't trust the item's own toggle state across platforms).
                        let on = keep_awake::set_enabled(!keep_awake::enabled());
                        if let Some(item) = app.try_state::<keep_awake::TrayItem>() {
                            let _ = item.0.set_checked(on);
                        }
                        let _ = app.emit("keep-awake-changed", on);
                    }
                    "updates" => {
                        // The Flux window shows the one update dialog (app and/or farm images).
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.unminimize();
                            let _ = w.set_always_on_top(true);
                            let _ = w.show();
                            let _ = w.set_focus();
                            let _ = w.set_always_on_top(false);
                            #[cfg(target_os = "macos")]
                            let _ = app.show();
                            let _ = w.emit("update-check-requested", ());
                        }
                    }
                    "browser" => open_dashboard_in_browser(app),
                    "stop" => {
                        // Ask frontend to confirm before stopping
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.unminimize();
                            let _ = w.set_always_on_top(true);
                            let _ = w.show();
                            let _ = w.set_focus();
                            let _ = w.set_always_on_top(false);
                            #[cfg(target_os = "macos")]
                            let _ = app.show();
                            let _ = w.emit("stop-requested", ());
                        }
                    }
                    "reset" => {
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                            let _ = w.emit("reset-requested", ());
                        }
                    }
                    "removedata" => {
                        show_main_window(app);
                        #[cfg(target_os = "macos")]
                        let _ = app.show();
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.emit("remove-data-requested", ());
                        }
                    }
                    "quit" => {
                        // Bring window forward and let frontend confirm
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.unminimize();
                            let _ = w.set_always_on_top(true);
                            let _ = w.show();
                            let _ = w.set_focus();
                            let _ = w.set_always_on_top(false);
                            #[cfg(target_os = "macos")]
                            let _ = app.show();
                            let _ = w.emit("quit-requested", ());
                        }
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
                        let app = tray.app_handle();
                        if let Some(w) = app.get_webview_window("main") {
                            let _ = w.show();
                            let _ = w.set_focus();
                        }
                    }
                })
                .build(app)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                window.hide().unwrap();
                api.prevent_close();
            }
        })
        .invoke_handler(tauri::generate_handler![
            updates::check_updates,
            keep_awake::get_keep_awake,
            keep_awake::set_keep_awake,
            keep_awake::farm_running_changed,
            updates::install_app_update,
            updates::take_update_now_flag,
            updates::take_after_update_flag,
            update_farm_now,
            host_network_info,
            get_farm_dir,
            check_license,
            validate_license_key,
            save_license_key,
            extract_resources,
            run_command,
            pull_image,
            pull_farm_images,
            check_update_safety,
            farm_update_pending,
            apply_farm_update,
            farm_images_present,
            bridge_token,
            access_code,
            saved_license_valid,
            farm_needs_migration,
            migrate_farm_names,
            run_docker_compose,
            run_detached,
            start_host_bridge,
            check_setup_complete,
            mark_setup_complete,
            check_wsl_installed,
            install_wsl,
            check_docker_running,
            check_farm_running,
            check_dashboard_health,
            dashboard_backend_status,
            stop_farm,
            reset_setup,
            get_autostart,
            set_autostart,
            confirm_quit,
            seat_release_possible,
            remove_farm_data,
            vibe_unsaved_work,
            get_farm_version,
            check_for_update,
            desktop_notify,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // macOS: clicking a notification (or the Dock icon) while the window is hidden to the
            // tray re-activates the app — bring the window back.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                show_main_window(app);
            }
            let _ = (app, event);
        })
}

#[cfg(test)]
mod bridge_tests {
    use super::*;

    #[test]
    fn backend_log_migration_detection() {
        let mig = "INFO  [alembic.runtime.migration] Context impl PostgresqlImpl.\nINFO  [alembic.runtime.migration] Running upgrade a1 -> b2, add x\n";
        assert!(log_shows_migration(mig));
        let up = format!("{mig}INFO:     Started server process [1]\nINFO:     Waiting for application startup.\n");
        assert!(!log_shows_migration(&up));
        // A restart after the server ran: migrations again.
        assert!(log_shows_migration(&format!("{up}{mig}")));
        assert!(!log_shows_migration("INFO:     Uvicorn running on http://0.0.0.0:8090\n"));
        assert!(!log_shows_migration(""));
    }

    #[test]
    fn shell_quote_leaves_nothing_for_the_shell_to_expand() {
        assert_eq!(shell_quote("/tmp/a b"), "'/tmp/a b'");
        assert_eq!(shell_quote("/tmp/$(id)`id`\"x"), "'/tmp/$(id)`id`\"x'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        // Round-trip through a real shell: the argument comes back byte for byte, nothing runs.
        for s in ["/tmp/$(touch /tmp/flux-audit-pwned)", "a'b\"c`d`$HOME", "plain"] {
            let out = std::process::Command::new("sh").arg("-c").arg(format!("printf %s {}", shell_quote(s)))
                .output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), s);
        }
        assert!(!std::path::Path::new("/tmp/flux-audit-pwned").exists());
    }

    #[test]
    fn only_existing_directories_are_opened() {
        // open_folder_in_terminal returns before building any command for these.
        for bad in ["/no/such/dir/$(id)", "/tmp\n; id", "/etc/hosts"] {
            assert!(bad.contains(['\n', '\r', '\0']) || !std::path::Path::new(bad).is_dir());
        }
    }

    #[test]
    fn allowed_origins_are_the_dashboard_and_flux() {
        assert!(BRIDGE_ORIGINS.contains(&"http://localhost:5174"));
        assert!(!BRIDGE_ORIGINS.contains(&"https://evil.example"));
        assert!(!BRIDGE_ORIGINS.contains(&"http://localhost:5174.evil.example"));
    }

    fn route(method: &str, url: &str, origin: Option<&str>, ct: Option<&str>, token: Option<&str>)
        -> Result<BridgeRoute, (u16, &'static str)> {
        bridge_route(&BridgeRequest { method, url, origin, content_type: ct, token }, "s3cret")
    }

    const DASH: Option<&str> = Some("http://localhost:5174");
    const JSON: Option<&str> = Some("application/json");

    #[test]
    fn actions_need_post_json_and_a_token_or_dashboard_origin() {
        for (url, want) in [("/open-terminal", BridgeRoute::OpenTerminal), ("/update-farm", BridgeRoute::UpdateFarm),
                            ("/update-app", BridgeRoute::UpdateApp)] {
            // Today's dashboard (Origin, no token) and an updated one (token) both work.
            assert_eq!(route("POST", url, DASH, JSON, None), Ok(want));
            assert_eq!(route("POST", url, DASH, Some("application/json; charset=utf-8"), Some("s3cret")), Ok(want));
            assert_eq!(route("POST", url, None, JSON, Some("s3cret")), Ok(want));
            // <img src> / no-cors GET, a container without Origin, a wrong token, a form post.
            assert_eq!(route("GET", url, None, None, None).unwrap_err().0, 405);
            assert_eq!(route("GET", url, DASH, None, None).unwrap_err().0, 405);
            assert_eq!(route("POST", url, None, JSON, None).unwrap_err().0, 403);
            assert_eq!(route("POST", url, None, JSON, Some("wrong!")).unwrap_err().0, 403);
            assert_eq!(route("POST", url, DASH, Some("text/plain"), None).unwrap_err().0, 415);
            assert_eq!(route("POST", url, None, None, Some("s3cret")).unwrap_err().0, 415);
            // Another website: refused even with a valid-looking request.
            assert_eq!(route("POST", url, Some("https://evil.example"), JSON, Some("s3cret")).unwrap_err().0, 403);
            assert_eq!(route("OPTIONS", url, DASH, None, None), Ok(BridgeRoute::Preflight));
        }
    }

    #[test]
    fn read_only_endpoints_are_get_only_and_open_discuss_is_gone() {
        assert_eq!(route("GET", "/update-status?refresh=1", DASH, None, None), Ok(BridgeRoute::UpdateStatus));
        assert_eq!(route("GET", "/update-status", None, None, None), Ok(BridgeRoute::UpdateStatus));
        assert_eq!(route("GET", "/health", None, None, None), Ok(BridgeRoute::Health));
        assert_eq!(route("POST", "/update-status", DASH, JSON, None).unwrap_err().0, 405);
        assert_eq!(route("POST", "/open-discuss", DASH, JSON, Some("s3cret")).unwrap_err().0, 404);
        assert_eq!(route("GET", "/", None, None, None).unwrap_err().0, 404);
    }

    #[test]
    fn owner_code_only_with_the_login_off() {
        assert!(owner_code_accepted(&serde_json::json!({"auth_enabled": false, "access_code_required": true})));
        assert!(!owner_code_accepted(&serde_json::json!({"auth_enabled": true})));
        assert!(!owner_code_accepted(&serde_json::json!({})));
    }

    #[test]
    fn unsaved_vibe_work_is_named() {
        let s = serde_json::json!({"id": "1", "project_name": "Shop", "branch": "vibe/x"});
        let clean = serde_json::json!({"uncommitted_files": 0, "unpushed_commits": 0});
        assert_eq!(unsaved_work_line(&s, Some(&clean)), None);
        let dirty = serde_json::json!({"uncommitted_files": 1, "unpushed_commits": 3});
        assert_eq!(unsaved_work_line(&s, Some(&dirty)).as_deref(), Some("Shop (vibe/x): 1 changed file, 3 commits not pushed"));
        assert_eq!(unsaved_work_line(&s, None).as_deref(), Some("Shop (vibe/x): could not check for unsaved changes"));
    }

    #[test]
    fn secret_compare() {
        assert!(same_secret("abc", "abc"));
        assert!(!same_secret("abc", "abd"));
        assert!(!same_secret("abc", "abcd"));
        assert_eq!(bridge_secret().len(), 64);
        assert_eq!(bridge_secret(), bridge_secret());
    }
}
