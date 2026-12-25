use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tauri::ipc::{InvokeBody, Request};
use tauri::{AppHandle, Manager};

static DIR: OnceLock<PathBuf> = OnceLock::new();
const INDEX: &str = "index.json";

pub fn setup(app: &AppHandle) {
    if let Ok(d) = app.path().app_data_dir() {
        let d = d.join("offline");
        let _ = fs::create_dir_all(&d);
        let d = d.canonicalize().unwrap_or(d);
        let _ = DIR.set(d);
    }
}

fn dir() -> Result<&'static PathBuf, String> {
    let d = DIR.get().ok_or("offline storage unavailable")?;
    fs::create_dir_all(d).map_err(|e| e.to_string())?;
    Ok(d)
}

fn safe(name: &str) -> Result<&str, String> {
    let ok = !name.is_empty()
        && name.len() <= 200
        && !name.starts_with('.')
        && name != INDEX
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if ok { Ok(name) } else { Err(format!("invalid file name: {name}")) }
}

pub fn resolve(path: &str) -> Option<PathBuf> {
    let base = DIR.get()?;
    let p = Path::new(path).canonicalize().ok()?;
    (p.parent() == Some(base.as_path())).then_some(p)
}

pub fn named(name: &str) -> Option<PathBuf> {
    resolve(&DIR.get()?.join(safe(name).ok()?).to_string_lossy())
}

fn write_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    let name = path.file_name().and_then(|n| n.to_str()).ok_or("bad path")?;
    let tmp = path.with_file_name(format!(".{name}.part"));
    fs::write(&tmp, data).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })
}

#[tauri::command]
pub fn offline_dir() -> Result<String, String> {
    dir().map(|d| d.to_string_lossy().into_owned())
}

#[tauri::command]
pub fn offline_save(request: Request) -> Result<u64, String> {
    let name = request.headers().get("x-name").and_then(|v| v.to_str().ok()).ok_or("missing name")?;
    let name = safe(name)?;
    let InvokeBody::Raw(data) = request.body() else { return Err("expected raw body".into()) };
    write_atomic(&dir()?.join(name), data)?;
    Ok(data.len() as u64)
}

#[tauri::command]
pub fn offline_delete(names: Vec<String>) -> Result<(), String> {
    let d = dir()?;
    for n in &names {
        match fs::remove_file(d.join(safe(n)?)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => {}
        }
    }
    Ok(())
}

#[tauri::command]
pub fn offline_files() -> Result<Vec<(String, u64)>, String> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir()?).map_err(|e| e.to_string())?.flatten() {
        let Ok(meta) = e.metadata() else { continue };
        let Some(name) = e.file_name().to_str().map(str::to_owned) else { continue };
        if meta.is_file() && safe(&name).is_ok() {
            out.push((name, meta.len()));
        }
    }
    Ok(out)
}

#[tauri::command]
pub fn offline_index_read() -> Result<Value, String> {
    match fs::read(dir()?.join(INDEX)) {
        Ok(b) => Ok(serde_json::from_slice(&b).unwrap_or(Value::Null)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
pub fn offline_index_write(index: Value) -> Result<(), String> {
    let data = serde_json::to_vec(&index).map_err(|e| e.to_string())?;
    write_atomic(&dir()?.join(INDEX), &data)
}

#[tauri::command]
pub fn offline_clear() -> Result<(), String> {
    for e in fs::read_dir(dir()?).map_err(|e| e.to_string())?.flatten() {
        if e.metadata().map(|m| m.is_file()).unwrap_or(false) {
            fs::remove_file(e.path()).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}
