//! Запись файлов настроек без обрыва: сначала во временный файл рядом, потом переименование.
//! Если программа или система оборвут запись, остаётся прежний файл целым, а не обрезанным
//! (иначе при следующем запуске настройки молча сбрасываются).

use std::io::Write;
use std::path::{Path, PathBuf};

/// Пишет `bytes` в `path` (папку создаёт при необходимости). На Windows переименование
/// заменяет существующий файл.
pub fn write(path: &Path, bytes: impl AsRef<[u8]>) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)?;
    }
    let mut tmp_name = path.as_os_str().to_owned();
    tmp_name.push(".tmp");
    let tmp = PathBuf::from(tmp_name);
    let result = write_then_rename(&tmp, path, bytes.as_ref());
    if result.is_err() {
        // не оставляем мусор рядом с настройками
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

fn write_then_rename(tmp: &Path, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::create(tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::write;

    #[test]
    fn creates_folder_and_overwrites() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sub").join("sidebar.json");
        write(&path, "первая").unwrap();
        write(&path, "вторая").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "вторая");
    }

    #[test]
    fn leaves_no_temporary_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fps.txt");
        write(&path, "120").unwrap();
        let names: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, vec![std::ffi::OsString::from("fps.txt")]);
    }
}
