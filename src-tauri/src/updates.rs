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

pub async fn install<R: Runtime>(app: &AppHandle<R>, automatic: bool) -> Result<bool, String> {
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
    if automatic && !auto_enabled(app) {
        return Ok(false);
    }
    #[cfg(target_os = "linux")]
    let bytes = {
        let rpm = tauri::utils::platform::bundle_type() == Some(tauri::utils::config::BundleType::Rpm);
        if rpm {
            let result = tauri::async_runtime::spawn_blocking(move || install_rpm(&bytes).map(|done| (done, bytes)))
                .await
                .map_err(|e| e.to_string())?;
            let (done, bytes) = result?;
            if done {
                app.restart();
            }
            bytes
        } else {
            bytes
        }
    };
    update.install(bytes).map_err(|e| e.to_string())?;
    app.restart();
}

#[cfg(target_os = "linux")]
fn install_rpm(bytes: &[u8]) -> Result<bool, String> {
    use std::{io::Write, os::unix::fs::DirBuilderExt, process::Command};

    if !bytes.starts_with(&[0xed, 0xab, 0xee, 0xdb]) {
        return Err("the update is not an rpm package".into());
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = std::env::temp_dir().join(format!("monochrome-update-{}-{stamp}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("package.rpm");
    let status = std::fs::File::create_new(&path)
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|e| e.to_string())
        .map(|_| Command::new("pkexec").args(["rpm", "-U", "--nosignature"]).arg(&path).status());
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir(&dir);
    match status? {
        Ok(status) if status.success() => Ok(true),
        Ok(status) => match status.code() {
            Some(126) => Err("the update was not authorised".into()),
            Some(127) => Ok(false),
            _ => Err(format!("rpm could not install the update ({status})")),
        },
        Err(_) => Ok(false),
    }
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
    install(&app, false).await
}
