use std::{
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};

use serde::{Deserialize, Serialize};
use tauri::{
    AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize, Runtime, WebviewWindow, WebviewWindowBuilder,
    WindowEvent, Wry,
};

const FILE: &str = "window.json";
const MIN_W: u32 = 480;
const MIN_H: u32 = 360;
const MINI: f64 = 320.0;
const MINI_MARGIN: f64 = 24.0;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Bounds {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    maximized: bool,
}

#[derive(Default)]
pub struct WindowState(Mutex<Option<Bounds>>, AtomicU64, AtomicBool);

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

fn place(app: &AppHandle<Wry>, window: &WebviewWindow<Wry>, bounds: &Bounds) {
    let _ = window.set_size(PhysicalSize::new(bounds.width, bounds.height));
    if on_screen(app, bounds) {
        let _ = window.set_position(PhysicalPosition::new(bounds.x, bounds.y));
    } else {
        let _ = window.center();
    }
}

pub fn apply(app: &AppHandle<Wry>, window: &WebviewWindow<Wry>) {
    let saved = *app.state::<WindowState>().0.lock().unwrap();
    if let Some(bounds) = saved.filter(|b| !b.maximized) {
        place(app, window, &bounds);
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

#[tauri::command]
pub fn window_mini(app: AppHandle<Wry>, window: WebviewWindow<Wry>, on: bool) -> Result<bool, String> {
    let state = app.state::<WindowState>();
    if state.2.load(Ordering::SeqCst) == on {
        return Ok(on);
    }
    if on {
        track(&app, &window);
        state.2.store(true, Ordering::SeqCst);
        if window.is_fullscreen().unwrap_or(false) {
            let _ = window.set_fullscreen(false);
        }
        if window.is_maximized().unwrap_or(false) {
            let _ = window.unmaximize();
        }
        if let Err(error) = window.set_size(LogicalSize::new(MINI, MINI)) {
            state.2.store(false, Ordering::SeqCst);
            return Err(error.to_string());
        }
        if let Ok(Some(monitor)) = window.current_monitor() {
            let area = monitor.work_area();
            let inset = ((MINI + MINI_MARGIN) * monitor.scale_factor()) as i32;
            let _ = window.set_position(PhysicalPosition::new(
                area.position.x + area.size.width as i32 - inset,
                area.position.y + area.size.height as i32 - inset - inset / 8,
            ));
        }
        let _ = window.set_always_on_top(true);
        return Ok(true);
    }
    let _ = window.set_always_on_top(false);
    let saved = *state.0.lock().unwrap();
    match saved {
        Some(bounds) if !bounds.maximized => place(&app, &window, &bounds),
        Some(bounds) => {
            place(&app, &window, &bounds);
            let _ = window.maximize();
        }
        None => {
            let _ = window.maximize();
        }
    }
    state.2.store(false, Ordering::SeqCst);
    Ok(false)
}

fn track(app: &AppHandle<Wry>, window: &WebviewWindow<Wry>) {
    if app.state::<WindowState>().2.load(Ordering::SeqCst) {
        return;
    }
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
