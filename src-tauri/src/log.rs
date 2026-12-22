use std::{fs, io::Write, path::PathBuf};

use parking_lot::Mutex;
use tauri::Manager;

const MAX_BYTES: u64 = 1024 * 1024;
const MAX_LINE: usize = 600;

static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

fn clean(line: &str) -> String {
    let words: Vec<String> = line
        .split_whitespace()
        .map(|word| match word.find("://") {
            Some(at) => {
                let start = word[..at]
                    .char_indices()
                    .rev()
                    .find(|(_, c)| !c.is_ascii_alphanumeric())
                    .map_or(0, |(i, c)| i + c.len_utf8());
                format!("{}[{} link]", &word[..start], &word[start..at])
            }
            None => word.to_string(),
        })
        .collect();
    let mut text = words.join(" ");
    if let Ok(home) = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }) {
        if home.len() > 1 {
            text = text.replace(&home, "~");
        }
    }
    text.chars().take(MAX_LINE).collect()
}

pub fn write(line: &str) {
    let line = clean(line);
    eprintln!("{line}");
    let guard = FILE.lock();
    let Some(path) = guard.as_ref() else { return };
    if fs::metadata(path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
        let _ = fs::rename(path, path.with_extension("old.log"));
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{} {line}", chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.3f"));
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::write(&format!($($arg)*)) };
}

pub fn setup(app: &tauri::AppHandle) {
    let Ok(dir) = app.path().app_log_dir() else { return };
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    *FILE.lock() = Some(dir.join("monochrome.log"));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        write(&format!("crash: {info}"));
        previous(info);
    }));
    write(&format!(
        "started {} on {} {} webview {}",
        app.package_info().version,
        std::env::consts::OS,
        std::env::consts::ARCH,
        tauri::webview_version().unwrap_or_default()
    ));
}

pub fn reveal(app: &tauri::AppHandle) {
    use tauri_plugin_opener::OpenerExt;
    let Some(path) = FILE.lock().clone() else { return };
    if let Err(error) = app.opener().reveal_item_in_dir(&path) {
        write(&format!("could not show the log file: {error}"));
    }
}

#[tauri::command]
pub fn log_write(line: String) {
    write(&line);
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn strips_links_and_newlines() {
        assert_eq!(clean("failed https://a.example/x?token=secret now"), "failed [https link] now");
        assert_eq!(clean("src=(https://a.example/s/abc)"), "src=([https link]");
        assert_eq!(clean("é“https://a.example/s"), "é“[https link]");
        assert_eq!(clean("one\ntwo"), "one two");
        assert_eq!(clean(&"a".repeat(5000)).len(), 600);
    }
}
