mod audio;
mod discord;
mod log;
mod media;
mod offline;
mod updates;
mod window;

use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Manager, WebviewUrl, WebviewWindowBuilder,
};

#[tauri::command]
fn open_external(app: tauri::AppHandle, url: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let target = tauri::Url::parse(&url).map_err(|e| e.to_string())?;
    if target.scheme() != "https" {
        return Err("invalid url".into());
    }
    app.opener().open_url(target.as_str(), None::<&str>).map_err(|e| e.to_string())
}

struct TrayLabels {
    disable: String,
    enable: String,
}

struct Tray {
    toggle: MenuItem<tauri::Wry>,
    log: MenuItem<tauri::Wry>,
    quit: MenuItem<tauri::Wry>,
    labels: std::sync::Mutex<TrayLabels>,
}

impl Tray {
    fn toggle_text(&self, on: bool) -> String {
        let labels = self.labels.lock().unwrap();
        if on { labels.disable.clone() } else { labels.enable.clone() }
    }
}

#[tauri::command]
fn tray_labels(app: tauri::AppHandle, disable: String, enable: String, quit: String, log: Option<String>) {
    let Some(tray) = app.try_state::<Tray>() else { return };
    *tray.labels.lock().unwrap() = TrayLabels { disable, enable };
    let on = app.state::<discord::Discord>().enabled();
    let _ = tray.toggle.set_text(tray.toggle_text(on));
    let _ = tray.quit.set_text(quit);
    if let Some(log) = log {
        let _ = tray.log.set_text(log);
    }
}

fn discord_flag(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    app.path().app_config_dir().ok().map(|dir| dir.join("discord-disabled"))
}

fn apply_discord(app: &tauri::AppHandle, on: bool) {
    app.state::<discord::Discord>().set_enabled(on);
    if let Some(tray) = app.try_state::<Tray>() {
        let _ = tray.toggle.set_text(tray.toggle_text(on));
    }
    let Some(path) = discord_flag(app) else { return };
    let saved = if on {
        if path.exists() { std::fs::remove_file(&path) } else { Ok(()) }
    } else {
        path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(&path, b""))
    };
    if let Err(error) = saved {
        crate::log!("could not save discord setting: {error}");
    }
}

#[tauri::command]
fn discord_enabled(state: tauri::State<discord::Discord>) -> bool {
    state.enabled()
}

#[tauri::command]
fn discord_set_enabled(app: tauri::AppHandle, enabled: bool) {
    apply_discord(&app, enabled);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(discord::Discord::new())
        .manage(window::WindowState::default())
        .manage(audio::AudioEngine::new())
        .invoke_handler(tauri::generate_handler![
            discord::discord_update_song,
            discord::discord_clear,
            discord_enabled,
            discord_set_enabled,
            open_external,
            log::log_write,
            tray_labels,
            window::window_fullscreen,
            window::window_mini,
            audio::audio_init,
            audio::audio_load,
            audio::audio_load_bytes,
            audio::audio_unload,
            audio::audio_batch,
            audio::audio_play,
            audio::audio_pause,
            audio::audio_seek,
            audio::audio_set_deck,
            audio::audio_main,
            audio::audio_fade,
            audio::audio_param,
            audio::audio_dsp,
            audio::audio_options,
            audio::audio_reopen,
            audio::audio_exclusive,
            audio::audio_tap,
            audio::audio_tap_read,
            audio::audio_peaks,
            audio::audio_peaks_bytes,
            audio::media_metadata,
            audio::media_playback,
            media::media_base,
            media::media_hold,
            media::media_drop,
            offline::offline_dir,
            offline::offline_save,
            offline::offline_delete,
            offline::offline_files,
            offline::offline_index_read,
            offline::offline_index_write,
            offline::offline_clear,
            updates::update_set_auto,
            updates::update_set_busy,
            updates::update_check,
            updates::update_install
        ])
        .setup(|app| {
            log::setup(app.handle());
            let updater_handle = app.handle().clone();

            #[cfg(not(debug_assertions))]
            tauri::async_runtime::spawn(async move {
                if updates::auto_enabled(&updater_handle) {
                    let _ = updates::install(&updater_handle, true).await;
                }
            });

            let window_handle = app.handle().clone();

            let builder = WebviewWindowBuilder::new(
                app,
                "main",
                WebviewUrl::App("index.html".into()),
            )
            .title("Monochrome Desktop")
            .initialization_script("window.__MONO_NATIVE_AUDIO__ = 1;")
            .resizable(true)
            .zoom_hotkeys_enabled(true);
            let main = window::restore(app.handle(), builder)
            .on_new_window(move |url, features| {
                let label = format!(
                    "popup-{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                );

                match WebviewWindowBuilder::new(
                    &window_handle,
                    label,
                    WebviewUrl::External(url),
                )
                .title("Monochrome Account Linker")
                .window_features(features)
                .build()
                {
                    Ok(window) => tauri::webview::NewWindowResponse::Create { window },
                    Err(error) => {
                        crate::log!("could not open popup: {error}");
                        tauri::webview::NewWindowResponse::Deny
                    }
                }
            });
            #[cfg(not(target_os = "windows"))]
            let main = main.on_download(|_, event| {
                if let tauri::webview::DownloadEvent::Finished { url, success: false, .. } = event {
                    crate::log!("download failed: {url}");
                }
                true
            });
            let main = main.build()?;
            window::apply(app.handle(), &main);

            audio::setup(app);
            offline::setup(app.handle());

            let rpc_on = !discord_flag(app.handle()).is_some_and(|path| path.exists());
            app.state::<discord::Discord>().set_enabled(rpc_on);

            let toggle_rpc = MenuItem::with_id(
                app,
                "toggle_rpc",
                if rpc_on { "Disable Discord RPC" } else { "Enable Discord RPC" },
                true,
                None::<&str>,
            )?;

            let show_log = MenuItem::with_id(app, "show_log", "Show log file", true, None::<&str>)?;

            let quit = MenuItem::with_id(
                app,
                "quit",
                "Quit",
                true,
                None::<&str>,
            )?;

            let menu = Menu::with_items(
                app,
                &[
                    &toggle_rpc,
                    &show_log,
                    &quit,
                ],
            )?;

            app.manage(Tray {
                toggle: toggle_rpc.clone(),
                log: show_log.clone(),
                quit: quit.clone(),
                labels: std::sync::Mutex::new(TrayLabels {
                    disable: "Disable Discord RPC".into(),
                    enable: "Enable Discord RPC".into(),
                }),
            });

            TrayIconBuilder::new()
                .icon(
                    app.default_window_icon()
                        .unwrap()
                        .clone()
                )
                .menu(&menu)
                .on_menu_event(move |app, event| {
                    match event.id().as_ref() {
                        "toggle_rpc" => {
                            apply_discord(app, !app.state::<discord::Discord>().enabled());
                        }

                        "show_log" => log::reveal(app),

                        "quit" => {
                            window::save(app);
                            app.exit(0);
                        }

                        _ => {}
                    }
                })
                .build(app)?;

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { .. } | tauri::RunEvent::Exit = event {
                window::save(app);
            }
        });
}