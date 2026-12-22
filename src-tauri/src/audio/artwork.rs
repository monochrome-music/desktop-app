use base64::{engine::general_purpose::STANDARD, Engine};
use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;

const MAX_BYTES: usize = 8 * 1024 * 1024;

pub fn store(dir: &Path, data_url: &str) -> Option<String> {
    let (_, encoded) = data_url.split_once(";base64,")?;
    if encoded.len() / 4 * 3 > MAX_BYTES {
        return None;
    }
    let bytes = STANDARD.decode(encoded).ok()?;
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    let name = format!("{:016x}.jpg", hasher.finish());
    fs::create_dir_all(dir).ok()?;
    let path = dir.join(&name);
    fs::write(&path, bytes).ok()?;
    for entry in fs::read_dir(dir).ok()?.flatten() {
        if entry.file_name() != name.as_str() {
            let _ = fs::remove_file(entry.path());
        }
    }
    file_url(&path)
}

#[cfg(windows)]
fn file_url(path: &Path) -> Option<String> {
    path.to_str().map(|p| format!("file://{p}"))
}

#[cfg(not(windows))]
fn file_url(path: &Path) -> Option<String> {
    tauri::Url::from_file_path(path).ok().map(String::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_only_the_current_artwork() {
        let dir = std::env::temp_dir().join(format!("monochrome artwork {}", std::process::id()));
        let first = store(&dir, "data:image/jpeg;base64,AQID").unwrap();
        assert!(first.starts_with("file://"));
        let second = store(&dir, "data:image/jpeg;base64,BAUG").unwrap();
        assert_ne!(first, second);
        let files: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).collect();
        assert_eq!(files.len(), 1);
        assert_eq!(fs::read(&files[0]).unwrap(), [4, 5, 6]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_anything_but_a_data_url() {
        let dir = std::env::temp_dir().join(format!("monochrome-artwork-none-{}", std::process::id()));
        assert_eq!(store(&dir, "https://example.com/cover.jpg"), None);
        assert_eq!(store(&dir, "data:image/jpeg;base64,!!"), None);
        assert!(!dir.exists());
    }
}
