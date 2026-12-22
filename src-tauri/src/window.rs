use std::{
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, Manager, PhysicalPosition, PhysicalSize, Runtime, WebviewWindow, WebviewWindowBuilder,
    WindowEvent, Wry,
};

const FILE: &str = "window.json";
const MIN_W: u32 = 480;
const MIN_H: u32 = 360;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Bounds {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    maximized: bool,
}

#[derive(Default)]
pub struct WindowState(Mutex<Option<Bounds>>, AtomicU64);

fn path<R: Runtime>(app: &AppHandle<R>) -> Option<PathBuf> {
    app.path().app_config_dir().ok().map(|dir| dir.join(FILE))
}

fn load<R: Runtime>(app: &AppHandle<R>) -> Option<Bounds> {
    let raw = fs::read(path(app)?).ok()?;
    let bounds: Bounds = serde_json::from_slice(&raw).ok()?;
    (bounds.width >= MIN_W && bounds.height >= MIN_H).then_some(bounds)
}

pub fn save<R: Runtime>(app: &AppHandle<R>) {
    let Some(bounds) = *app.state::<WindowState>().0.lock().unwrap() else { return };
    let Some(file) = path(app) else { return };
    if let Some(dir) = file.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(raw) = serde_json::to_vec(&bounds) {
        let _ = fs::write(file, raw);
    }
}

fn on_screen<R: Runtime>(app: &AppHandle<R>, bounds: &Bounds) -> bool {
    let Ok(monitors) = app.available_monitors() else { return false };
    let cx = bounds.x + bounds.width as i32 / 2;
    let cy = bounds.y + 16;
    monitors.iter().any(|m| {
        let p = m.position();
        let s = m.size();
        cx >= p.x && cx < p.x + s.width as i32 && cy >= p.y && cy < p.y + s.height as i32
    })
}

pub fn restore<'a, M: Manager<Wry>>(
    app: &AppHandle<Wry>,
    builder: WebviewWindowBuilder<'a, Wry, M>,
) -> WebviewWindowBuilder<'a, Wry, M> {
    match load(app) {
        Some(bounds) => {
            *app.state::<WindowState>().0.lock().unwrap() = Some(bounds);
            builder.maximized(bounds.maximized)
        }
        None => builder.maximized(true),
    }
}

pub fn apply(app: &AppHandle<Wry>, window: &WebviewWindow<Wry>) {
    let saved = *app.state::<WindowState>().0.lock().unwrap();
    if let Some(bounds) = saved {
        if !bounds.maximized {
            let _ = window.set_size(PhysicalSize::new(bounds.width, bounds.height));
            if on_screen(app, &bounds) {
                let _ = window.set_position(PhysicalPosition::new(bounds.x, bounds.y));
            } else {
                let _ = window.center();
            }
        }
    }
    let handle = app.clone();
    let tracked = window.clone();
    window.on_window_event(move |event| match event {
        WindowEvent::Moved(_) | WindowEvent::Resized(_) => track(&handle, &tracked),
        WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed => save(&handle),
        _ => {}
    });
}

#[tauri::command]
pub fn window_fullscreen(window: WebviewWindow<Wry>, on: Option<bool>) -> Result<bool, String> {
    if let Some(on) = on {
        window.set_fullscreen(on).map_err(|e| e.to_string())?;
        return Ok(on);
    }
    window.is_fullscreen().map_err(|e| e.to_string())
}

fn track(app: &AppHandle<Wry>, window: &WebviewWindow<Wry>) {
    if window.is_minimized().unwrap_or(false) || window.is_fullscreen().unwrap_or(false) {
        return;
    }
    let maximized = window.is_maximized().unwrap_or(false);
    let state = app.state::<WindowState>();
    let mut slot = state.0.lock().unwrap();
    if maximized {
        let mut bounds = slot.unwrap_or_default();
        bounds.maximized = true;
        if bounds.width < MIN_W {
            return;
        }
        *slot = Some(bounds);
        drop(slot);
        schedule(app);
        return;
    }
    let (Ok(pos), Ok(size)) = (window.outer_position(), window.inner_size()) else { return };
    if size.width < MIN_W || size.height < MIN_H {
        return;
    }
    *slot = Some(Bounds { x: pos.x, y: pos.y, width: size.width, height: size.height, maximized: false });
    drop(slot);
    schedule(app);
}

fn schedule(app: &AppHandle<Wry>) {
    let generation = app.state::<WindowState>().1.fetch_add(1, Ordering::SeqCst) + 1;
    let handle = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(500));
        if handle.state::<WindowState>().1.load(Ordering::SeqCst) == generation {
            save(&handle);
        }
    });
}
