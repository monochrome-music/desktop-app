use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_updater::UpdaterExt;

static BUSY: AtomicBool = AtomicBool::new(false);

fn flag_path<R: Runtime>(app: &AppHandle<R>) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|dir| dir.join("auto-update-disabled"))
}

pub fn auto_enabled<R: Runtime>(app: &AppHandle<R>) -> bool {
    flag_path(app).map_or(true, |path| !path.exists())
}

pub async fn install<R: Runtime>(app: &AppHandle<R>) -> Result<bool, String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let bytes = update.download(|_, _| {}, || {}).await.map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(|| {
        while BUSY.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_secs(2));
        }
    })
    .await
    .map_err(|e| e.to_string())?;
    update.install(bytes).map_err(|e| e.to_string())?;
    app.restart();
}

#[tauri::command]
pub fn update_set_busy(busy: bool) {
    BUSY.store(busy, Ordering::Relaxed);
}

#[tauri::command]
pub fn update_set_auto(app: AppHandle, enabled: bool) -> Result<(), String> {
    let path = flag_path(&app).ok_or("no config dir")?;
    if enabled {
        if path.exists() {
            std::fs::remove_file(&path).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(&path, b"").map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_check(app: AppHandle) -> Result<Option<String>, String> {
    let updater = app.updater().map_err(|e| e.to_string())?;
    let update = updater.check().await.map_err(|e| e.to_string())?;
    Ok(update.map(|u| u.version))
}

#[tauri::command]
pub async fn update_install(app: AppHandle) -> Result<bool, String> {
    install(&app).await
}
