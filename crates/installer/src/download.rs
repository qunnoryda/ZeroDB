//! Загрузка yt-dlp (её делает сам адаптер) и deno с официальных страниц выпусков на GitHub с проверкой SHA-256.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};

pub const DENO_ZIP: &str = "deno-x86_64-pc-windows-msvc.zip";
pub const DENO_URL: &str = "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip";
pub const DENO_SUM_URL: &str =
    "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip.sha256sum";

fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .user_agent(concat!("ZeroDB-Setup/", env!("CARGO_PKG_VERSION")))
        .build();
    ureq::Agent::new_with_config(config)
}

fn get_text(url: &str) -> Result<String, String> {
    agent()
        .get(url)
        .call()
        .map_err(|e| format!("{url}: {e}"))?
        .into_body()
        .read_to_string()
        .map_err(|e| format!("{url}: {e}"))
}

/// Хеш из файла контрольных сумм: строка `<sha256>  <имя>` (или `*<имя>`), либо первый 64-значный
/// шестнадцатеричный токен, если имени в файле нет (как у `.sha256sum` у deno).
pub fn find_sha256(sums: &str, name: &str) -> Option<String> {
    let is_hex = |t: &str| t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit());
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(hash), Some(file)) = (parts.next(), parts.next())
            && is_hex(hash)
            && file.trim_start_matches('*') == name
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    let named = sums.lines().any(|l| l.split_whitespace().count() >= 2 && l.split_whitespace().next().is_some_and(is_hex));
    if named {
        return None; // в файле есть имена, но нашего нет
    }
    sums.split_whitespace().find(|t| is_hex(t)).map(str::to_ascii_lowercase)
}

/// Скачивает `url` в `dest` (через `.part`), проверяет SHA-256, сообщает долю 0..1.
pub fn download_verified(url: &str, expected_sha256: &str, dest: &Path, progress: &dyn Fn(f32)) -> Result<(), String> {
    let resp = agent().get(url).call().map_err(|e| format!("{url}: {e}"))?;
    let total: Option<u64> =
        resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok());
    let mut reader = resp.into_body().into_reader();
    let part = dest.with_extension("part");
    let mut file = std::fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("загрузка прервана: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", part.display()))?;
        got += n as u64;
        if let Some(t) = total.filter(|t| *t > 0) {
            progress((got as f64 / t as f64) as f32);
        }
    }
    drop(file);
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha256) {
        let _ = std::fs::remove_file(&part);
        return Err(format!("контрольная сумма не совпала: {url}"));
    }
    std::fs::rename(&part, dest).map_err(|e| format!("{}: {e}", dest.display()))
}

/// Распакованный yt-dlp в папку адаптера: качает и проверяет сам адаптер (`--install-ytdlp`), тем же кодом, что и
/// при обновлении. Проценты он печатает строками.
pub fn fetch_ytdlp(dir: &Path, progress: &dyn Fn(f32)) -> Result<(), String> {
    use std::io::BufRead;
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    let mut child = std::process::Command::new(dir.join(crate::plan::ADAPTER_EXE))
        .arg("--install-ytdlp")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(crate::win::CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("адаптер не запустился: {e}"))?;
    if let Some(out) = child.stdout.take() {
        for pct in std::io::BufReader::new(out).lines().map_while(Result::ok).filter_map(|l| l.trim().parse::<f32>().ok()) {
            progress(pct / 100.0);
        }
    }
    let out = child.wait_with_output().map_err(|e| format!("адаптер: {e}"))?;
    if out.status.success() { Ok(()) } else { Err(format!("yt-dlp: {}", String::from_utf8_lossy(&out.stderr).trim())) }
}

/// deno.exe в папку адаптера: архив во временную папку, распаковка системным tar.exe.
pub fn fetch_deno(dir: &Path, progress: &dyn Fn(f32)) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let sum = get_text(DENO_SUM_URL)?;
    let hash = find_sha256(&sum, DENO_ZIP).ok_or("не найдена контрольная сумма deno")?;
    let zip = std::env::temp_dir().join(format!("zerodb-setup-{}-{DENO_ZIP}", std::process::id()));
    download_verified(DENO_URL, &hash, &zip, progress)?;
    let tar = std::env::var_os("SystemRoot")
        .map(|r| Path::new(&r).join("System32").join("tar.exe"))
        .filter(|p| p.is_file())
        .ok_or("не найден tar.exe (нужна Windows 10 1803 или новее)")?;
    let out = std::process::Command::new(tar)
        .arg("-xf")
        .arg(&zip)
        .arg("-C")
        .arg(dir)
        .arg(crate::plan::DENO_EXE)
        .creation_flags(crate::win::CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("tar: {e}"));
    let _ = std::fs::remove_file(&zip);
    let out = out?;
    if !out.status.success() || !dir.join(crate::plan::DENO_EXE).is_file() {
        return Err(format!("не удалось распаковать deno: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const H1: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const H2: &str = "ABCDEFabcdef0000000000000000000000000000000000000000000000000000";

    #[test]
    fn sums_by_name() {
        let sums = format!("{H1}  yt-dlp\n{H2}  yt-dlp.exe\n{H1} *yt-dlp_x86.exe\n");
        assert_eq!(find_sha256(&sums, "yt-dlp.exe").as_deref(), Some(H2.to_ascii_lowercase().as_str()));
        assert_eq!(find_sha256(&sums, "yt-dlp_x86.exe").as_deref(), Some(H1));
        assert_eq!(find_sha256(&sums, "nope.exe"), None);
    }

    #[test]
    fn sums_single_hash() {
        assert_eq!(find_sha256(&format!("{H1}\n"), DENO_ZIP).as_deref(), Some(H1));
        assert_eq!(find_sha256(&format!("Hash: {H1}"), DENO_ZIP).as_deref(), Some(H1));
        assert_eq!(find_sha256("garbage", DENO_ZIP), None);
    }

    /// Живая проверка: `ZERODB_ADAPTER_DIR` — папка с собранным `zerodb-ytdlp.exe`.
    #[test]
    #[ignore = "качает yt-dlp с GitHub"]
    fn adapter_installs_ytdlp() {
        let dir = std::path::PathBuf::from(std::env::var_os("ZERODB_ADAPTER_DIR").unwrap());
        let top = std::cell::Cell::new(0.0f32);
        fetch_ytdlp(&dir, &|f| top.set(top.get().max(f))).unwrap();
        assert_eq!(top.get(), 1.0);
        assert!(!dir.join(crate::plan::YTDLP_EXE).exists(), "однофайловый заменён");
        let missing = fetch_ytdlp(&dir.join("нет"), &|_| {});
        assert!(missing.is_err());
    }

    #[test]
    fn bad_checksum_rejected() {
        // локальный HTTP-сервер на один ответ
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut s, _) = listener.accept().unwrap();
                let mut req = [0u8; 1024];
                let _ = s.read(&mut req);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello");
            }
        });
        let dir = std::env::temp_dir().join(format!("zerodb-dl-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("f.bin");
        let url = format!("http://{addr}/f");
        assert!(download_verified(&url, H1, &dest, &|_| {}).is_err());
        assert!(!dest.exists() && !dest.with_extension("part").exists());
        let good = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"; // sha256("hello")
        download_verified(&url, good, &dest, &|_| {}).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"hello");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
