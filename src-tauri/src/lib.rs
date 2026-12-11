mod audio;
mod offline;

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    sync::{Arc, Mutex},
};
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIconBuilder,
    Manager, State, WebviewUrl, WebviewWindowBuilder,
};
use tauri_plugin_updater::UpdaterExt;

#[cfg(target_os = "windows")]
use std::fs::OpenOptions;

#[cfg(not(target_os = "windows"))]
use std::os::unix::net::UnixStream;

const CLIENT_ID: &str = "1534975256723456110";

#[cfg(target_os = "windows")]
type DiscordStream = std::fs::File;

#[cfg(not(target_os = "windows"))]
type DiscordStream = std::os::unix::net::UnixStream;

pub struct DiscordIPC {
    pipe: DiscordStream,
}

pub struct DiscordState {
    pub client: Mutex<Option<DiscordIPC>>,
    pub enabled: Mutex<bool>,
}

impl DiscordState {
    pub fn new() -> Self {
        let client = DiscordIPC::connect().ok();

        if client.is_some() {
            println!("discord RPC connected");
        } else {
            println!("discord RPC unavailable");
        }

        Self {
            client: Mutex::new(client),
            enabled: Mutex::new(true),
        }
    }
}

impl DiscordIPC {
    fn connect() -> Result<Self, Box<dyn std::error::Error>> {
        for i in 0..10 {
            #[cfg(target_os = "windows")]
            let pipe = {
                let path = format!(r"\\.\pipe\discord-ipc-{}", i);

                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(path)
            };

            #[cfg(not(target_os = "windows"))]
            let pipe = {
                let path = if cfg!(target_os = "macos") {
                    format!(
                        "{}/Library/Application Support/discord/ipc-{}",
                        std::env::var("HOME")?,
                        i
                    )
                } else {
                    format!("/tmp/discord-ipc-{}", i)
                };

                UnixStream::connect(path)
            };

            if let Ok(mut pipe) = pipe {
                let handshake = json!({
                    "v": 1,
                    "client_id": CLIENT_ID
                });

                write_frame(
                    &mut pipe,
                    0,
                    handshake.to_string().as_bytes(),
                )?;

                read_frame(&mut pipe)?;

                return Ok(Self { pipe });
            }
        }

        Err("discord pipe not found".into())
    }

    pub fn update(
        &mut self,
        title: String,
        artist: String,
        artwork: String,
        position: f64,
        duration: f64,
        playing: bool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let now = chrono::Utc::now().timestamp();

        let mut activity = json!({
            "type": 2,
            "details": title,
            "state": artist,
            "assets": {
                "large_image": artwork,
                "small_image": "monochrome",
                "small_text": "Monochrome"
            },
            "buttons": [
                "Listen on Monochrome"
            ]
        });

        if playing {
            let start = now - position.floor() as i64;
            let end = start + duration.floor() as i64;

            activity["timestamps"] = json!({
                "start": start,
                "end": end
            });
        }

        let payload = json!({
            "cmd": "SET_ACTIVITY",
            "args": {
                "pid": std::process::id(),
                "activity": activity
            },
            "nonce": format!("{}", now)
        });

        write_frame(
            &mut self.pipe,
            1,
            payload.to_string().as_bytes(),
        )?;

        read_frame(&mut self.pipe)?;

        Ok(())
    }
}

fn write_frame<T: Write>(
    pipe: &mut T,
    opcode: u32,
    data: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut header = Vec::new();

    header.write_u32::<LittleEndian>(opcode)?;
    header.write_u32::<LittleEndian>(data.len() as u32)?;

    pipe.write_all(&header)?;
    pipe.write_all(data)?;

    Ok(())
}

fn read_frame<T: Read>(
    pipe: &mut T,
) -> Result<Value, Box<dyn std::error::Error>> {
    let mut header = [0u8; 8];

    pipe.read_exact(&mut header)?;

    let mut cursor = std::io::Cursor::new(header);

    cursor.read_u32::<LittleEndian>()?;

    let length = cursor.read_u32::<LittleEndian>()?;

    let mut data = vec![0u8; length as usize];

    pipe.read_exact(&mut data)?;

    Ok(serde_json::from_slice(&data)?)
}

pub fn update_song(
    state: &DiscordState,
    title: String,
    artist: String,
    artwork: String,
    position: f64,
    duration: f64,
    playing: bool,
) {
    {
        let enabled = state.enabled.lock().unwrap();

        if !*enabled {
            return;
        }
    }

    if !playing {
        clear_activity(state);
        return;
    }

    let mut lock = state.client.lock().unwrap();

    if let Some(client) = lock.as_mut() {
        if let Err(e) = client.update(
            title,
            artist,
            artwork,
            position,
            duration,
            playing,
        ) {
            println!("discord update failed: {}", e);
        }
    }
}

pub fn clear_activity(state: &DiscordState) {
    let mut lock = state.client.lock().unwrap();

    if let Some(client) = lock.as_mut() {
        let payload = json!({
            "cmd": "SET_ACTIVITY",
            "args": {
                "pid": std::process::id(),
                "activity": null
            },
            "nonce": format!(
                "{}",
                chrono::Utc::now().timestamp()
            )
        });

        if let Err(e) = write_frame(
            &mut client.pipe,
            1,
            payload.to_string().as_bytes(),
        ) {
            println!(
                "Failed clearing Discord RPC: {}",
                e
            );
        }

        let _ = read_frame(&mut client.pipe);
    }
}

#[tauri::command]
fn greet(name: &str) -> String {
    format!("Hello, {}! You've been greeted from Rust!", name)
}

#[tauri::command]
fn discord_update_song(
    title: String,
    artist: String,
    artwork: String,
    position: f64,
    duration: f64,
    playing: bool,
    state: State<DiscordState>,
) {
    update_song(
        &state,
        title,
        artist,
        artwork,
        position,
        duration,
        playing,
    );
}

#[tauri::command]
async fn oauth_open(app: tauri::AppHandle, url: String) -> Result<Option<String>, String> {
    let target = tauri::Url::parse(&url).map_err(|e| e.to_string())?;
    if target.scheme() != "https" {
        return Err("invalid url".into());
    }
    if let Some(w) = app.get_webview_window("oauth") {
        let _ = w.destroy();
    }
    let (tx, rx) = std::sync::mpsc::channel::<Option<String>>();
    let tx = Arc::new(Mutex::new(Some(tx)));
    let nav = tx.clone();
    let handle = app.clone();
    let window = WebviewWindowBuilder::new(&app, "oauth", WebviewUrl::External(target))
        .title("Sign in")
        .inner_size(520.0, 760.0)
        .center()
        .on_navigation(move |u| {
            if u.scheme() != "monochrome" {
                return true;
            }
            if let Some(s) = nav.lock().unwrap().take() {
                let _ = s.send(Some(u.to_string()));
            }
            let h = handle.clone();
            tauri::async_runtime::spawn(async move {
                if let Some(w) = h.get_webview_window("oauth") {
                    let _ = w.destroy();
                }
            });
            false
        })
        .build()
        .map_err(|e| e.to_string())?;
    let closed = tx.clone();
    window.on_window_event(move |e| {
        if let tauri::WindowEvent::Destroyed = e {
            if let Some(s) = closed.lock().unwrap().take() {
                let _ = s.send(None);
            }
        }
    });
    tauri::async_runtime::spawn_blocking(move || rx.recv().ok().flatten())
        .await
        .map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(DiscordState::new())
        .manage(audio::AudioEngine::new())
        .invoke_handler(tauri::generate_handler![
            greet,
            discord_update_song,
            oauth_open,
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
                            let state =
                                app.state::<DiscordState>();

                            let mut enabled =
                                state.enabled
                                    .lock()
                                    .unwrap();

                            *enabled = !*enabled;

                            if *enabled {
                                toggle_rpc_clone
                                    .set_text(
                                        "Disable Discord RPC"
                                    )
                                    .unwrap();

                                println!(
                                    "discord RPC enabled"
                                );
                            } else {
                                toggle_rpc_clone
                                    .set_text(
                                        "Enable Discord RPC"
                                    )
                                    .unwrap();

                                clear_activity(&state);

                                println!(
                                    "discord RPC disabled"
                                );
                            }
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