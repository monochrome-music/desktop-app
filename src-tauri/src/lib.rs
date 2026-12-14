mod audio;
mod discord;
mod offline;

use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Manager, WebviewUrl, WebviewWindowBuilder,
};
use tauri_plugin_updater::UpdaterExt;

#[tauri::command]
fn open_external(app: tauri::AppHandle, url: String) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let target = tauri::Url::parse(&url).map_err(|e| e.to_string())?;
    if target.scheme() != "https" {
        return Err("invalid url".into());
    }
    app.opener().open_url(target.as_str(), None::<&str>).map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(discord::Discord::new())
        .manage(audio::AudioEngine::new())
        .invoke_handler(tauri::generate_handler![
            discord::discord_update_song,
            discord::discord_clear,
            open_external,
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
            audio::audio_tap,
            audio::audio_tap_read,
            audio::audio_peaks,
            audio::audio_peaks_bytes,
            audio::media_metadata,
            audio::media_playback,
            offline::offline_dir,
            offline::offline_save,
            offline::offline_delete,
            offline::offline_files,
            offline::offline_index_read,
            offline::offline_index_write,
            offline::offline_clear
        ])
        .setup(|app| {
            let updater_handle = app.handle().clone();

            #[cfg(not(debug_assertions))]
            tauri::async_runtime::spawn(async move {
                if let Ok(updater) = updater_handle.updater() {
                    if let Ok(Some(update)) = updater.check().await {
                        if update
                            .download_and_install(|_, _| {}, || {})
                            .await
                            .is_ok()
                        {
                            updater_handle.restart();
                        }
                    }
                }
            });

            let window_handle = app.handle().clone();

            WebviewWindowBuilder::new(
                app,
                "main",
                WebviewUrl::App("index.html".into()),
            )
            .title("Monochrome Desktop")
            .initialization_script("window.__MONO_NATIVE_AUDIO__ = 1;")
            .resizable(true)
            .maximized(true)
            .on_new_window(move |url, features| {
                let label = format!(
                    "popup-{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                );

                let window = WebviewWindowBuilder::new(
                    &window_handle,
                    label,
                    WebviewUrl::External(url),
                )
                .title("Monochrome Account Linker")
                .window_features(features)
                .build()
                .unwrap();

                tauri::webview::NewWindowResponse::Create {
                    window,
                }
            })
            .build()?;

            audio::setup(app);
            offline::setup(app.handle());

            let toggle_rpc = MenuItem::with_id(
                app,
                "toggle_rpc",
                "Disable Discord RPC",
                true,
                None::<&str>,
            )?;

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
                    &quit,
                ],
            )?;

            let toggle_rpc_clone = toggle_rpc.clone();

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
                            let on = app.state::<discord::Discord>().toggle();
                            let _ = toggle_rpc_clone.set_text(if on { "Disable Discord RPC" } else { "Enable Discord RPC" });
                        }

                        "quit" => {
                            app.exit(0);
                        }

                        _ => {}
                    }
                })
                .build(app)?;

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}