use crossbeam_channel::Sender;
use serde_json::{json, Value};

#[cfg(desktop)]
mod imp {
    use super::*;
    use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig, SeekDirection};
    use std::cell::RefCell;
    use std::time::Duration;

    thread_local! {
        static CONTROLS: RefCell<Option<MediaControls>> = const { RefCell::new(None) };
    }

    pub fn init(window: &tauri::WebviewWindow, events: Sender<Value>) {
        #[cfg(target_os = "windows")]
        let hwnd = window.hwnd().ok().map(|h| h.0 as *mut std::ffi::c_void);
        #[cfg(not(target_os = "windows"))]
        let hwnd = {
            let _ = window;
            None
        };
        let config = PlatformConfig { dbus_name: "monochrome_desktop", display_name: "Monochrome", hwnd };
        let mut controls = match MediaControls::new(config) {
            Ok(c) => c,
            Err(e) => {
                crate::log!("media controls unavailable: {e:?}");
                return;
            }
        };
        let attached = controls.attach(move |ev: MediaControlEvent| {
            let v = match ev {
                MediaControlEvent::Play => json!({ "action": "play" }),
                MediaControlEvent::Pause => json!({ "action": "pause" }),
                MediaControlEvent::Toggle => json!({ "action": "toggle" }),
                MediaControlEvent::Next => json!({ "action": "nexttrack" }),
                MediaControlEvent::Previous => json!({ "action": "previoustrack" }),
                MediaControlEvent::Stop => json!({ "action": "stop" }),
                MediaControlEvent::Seek(SeekDirection::Forward) => json!({ "action": "seekforward" }),
                MediaControlEvent::Seek(SeekDirection::Backward) => json!({ "action": "seekbackward" }),
                MediaControlEvent::SeekBy(SeekDirection::Forward, d) => {
                    json!({ "action": "seekforward", "seekOffset": d.as_secs_f64() })
                }
                MediaControlEvent::SeekBy(SeekDirection::Backward, d) => {
                    json!({ "action": "seekbackward", "seekOffset": d.as_secs_f64() })
                }
                MediaControlEvent::SetPosition(MediaPosition(p)) => {
                    json!({ "action": "seekto", "seekTime": p.as_secs_f64() })
                }
                MediaControlEvent::Raise => json!({ "action": "raise" }),
                _ => return,
            };
            let mut v = v;
            v["type"] = json!("media");
            let _ = events.send(v);
        });
        if let Err(e) = attached {
            crate::log!("media controls attach failed: {e:?}");
            return;
        }
        CONTROLS.with(|c| *c.borrow_mut() = Some(controls));
    }

    pub fn set_metadata(title: String, artist: String, album: String, artwork: Option<String>, duration: Option<f64>) {
        CONTROLS.with(|c| {
            if let Some(ctl) = c.borrow_mut().as_mut() {
                let _ = ctl.set_metadata(MediaMetadata {
                    title: Some(&title),
                    artist: Some(&artist),
                    album: Some(&album),
                    cover_url: artwork.as_deref(),
                    duration: duration.filter(|d| d.is_finite() && *d > 0.0).map(Duration::from_secs_f64),
                });
            }
        });
    }

    pub fn set_playback(state: String, position: Option<f64>) {
        CONTROLS.with(|c| {
            if let Some(ctl) = c.borrow_mut().as_mut() {
                let progress = position
                    .filter(|p| p.is_finite() && *p >= 0.0)
                    .map(|p| MediaPosition(Duration::from_secs_f64(p)));
                let pb = match state.as_str() {
                    "playing" => MediaPlayback::Playing { progress },
                    "paused" => MediaPlayback::Paused { progress },
                    _ => MediaPlayback::Stopped,
                };
                let _ = ctl.set_playback(pb);
            }
        });
    }
}

#[cfg(not(desktop))]
mod imp {
    use super::*;
    pub fn init(_window: &tauri::WebviewWindow, _events: Sender<Value>) {}
    pub fn set_metadata(_t: String, _a: String, _al: String, _art: Option<String>, _d: Option<f64>) {}
    pub fn set_playback(_s: String, _p: Option<f64>) {}
}

pub use imp::*;
