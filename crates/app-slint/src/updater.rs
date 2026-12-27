//! Проверка обновлений через GitHub Releases и установка новой версии.
//!
//! Схема: `check` спрашивает последний выпуск, `download` качает его установщик во временную
//! папку (с проверкой SHA-256, если GitHub её сообщил), после выхода из плеера `launch_pending`
//! запускает установщик с `/update` — он заменяет файлы и снова открывает ZeroDB.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use core_model::i18n::{tr, trf};
use sha2::{Digest, Sha256};

/// Последний выпуск в публичном репозитории.
const LATEST_URL: &str = "https://api.github.com/repos/qunnoryda/ZeroDB/releases/latest";
/// Страница выпусков — если поставить автоматически нельзя.
pub const RELEASES_PAGE: &str = "https://github.com/qunnoryda/ZeroDB/releases/latest";
pub const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// Версия для людей: `2.0.0-preview` → `2.0-preview`, `1.5.0` → `1.5`, `1.4.2` → `1.4.2`
/// (нулевой третий номер не показываем; хвост пробной версии остаётся).
pub fn display_version(v: &str) -> String {
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let core = core.strip_suffix(".0").filter(|c| c.contains('.')).unwrap_or(core);
    match pre {
        Some(p) => format!("{core}-{p}"),
        None => core.to_owned(),
    }
}

/// Установщик рядом с плеером: признак установки из установщика (а не сборки из исходников).
const UNINSTALLER: &str = "uninstall.exe";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Release {
    /// Версия без «v»: `1.3.0`.
    pub version: String,
    /// Страница выпуска («Что нового»).
    pub page_url: String,
    /// Установщик: ссылка, размер и SHA-256 (если есть).
    pub installer: Option<Asset>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
    pub sha256: Option<String>,
}

/// `body` — общий предел на чтение тела ответа: без него зависший сервер подвешивает поток навсегда.
fn agent(body: Duration) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_recv_response(Some(Duration::from_secs(20)))
        .timeout_recv_body(Some(body))
        .user_agent(concat!("ZeroDB/", env!("CARGO_PKG_VERSION")))
        .build();
    ureq::Agent::new_with_config(config)
}

/// Версия `a.b.c` числами и признак выпуска: пробная (`-rc.1`, `-beta`) младше выпуска той же
/// версии, поэтому с 1.4.0-rc.1 предлагается обновиться до 1.4.0.
fn parse_version(v: &str) -> Option<(u32, u32, u32, bool)> {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let v = v.split('+').next()?;
    let (core, pre) = match v.split_once('-') {
        Some((c, _)) => (c, true),
        None => (v, false),
    };
    let mut it = core.split('.').map(|p| p.parse::<u32>().ok());
    let major = it.next()??;
    let minor = it.next().unwrap_or(Some(0))?;
    let patch = it.next().unwrap_or(Some(0))?;
    Some((major, minor, patch, !pre))
}

/// `candidate` новее `current`.
pub fn is_newer(candidate: &str, current: &str) -> bool {
    matches!((parse_version(candidate), parse_version(current)), (Some(a), Some(b)) if a > b)
}

/// Разбор ответа `releases/latest`.
pub fn parse_release(json: &serde_json::Value) -> Option<Release> {
    if json.get("draft").and_then(|v| v.as_bool()) == Some(true) || json.get("prerelease").and_then(|v| v.as_bool()) == Some(true) {
        return None;
    }
    let tag = json.get("tag_name")?.as_str()?;
    let version = tag.trim_start_matches(['v', 'V']).to_owned();
    parse_version(&version)?;
    let page_url = json.get("html_url").and_then(|v| v.as_str()).unwrap_or(RELEASES_PAGE).to_owned();
    let installer = json.get("assets").and_then(|a| a.as_array()).and_then(|assets| {
        assets.iter().find_map(|a| {
            let name = a.get("name")?.as_str()?;
            let lower = name.to_ascii_lowercase();
            if !(lower.starts_with("zerodb-setup") && lower.ends_with(".exe")) {
                return None;
            }
            let url = a.get("browser_download_url")?.as_str()?;
            if !url.starts_with("https://github.com/") {
                return None;
            }
            let sha256 = a
                .get("digest")
                .and_then(|d| d.as_str())
                .and_then(|d| d.strip_prefix("sha256:"))
                .filter(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
                .map(str::to_ascii_lowercase);
            Some(Asset {
                name: name.to_owned(),
                url: url.to_owned(),
                size: a.get("size").and_then(|s| s.as_u64()).unwrap_or(0),
                sha256,
            })
        })
    });
    Some(Release { version, page_url, installer })
}

/// Последний выпуск, если он новее текущей версии.
pub fn check() -> Result<Option<Release>, String> {
    let body = agent(Duration::from_secs(30))
        .get(LATEST_URL)
        .header("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| trf("GitHub не ответил: {}", &[&e]))?
        .into_body()
        .read_to_string()
        .map_err(|e| trf("GitHub: {}", &[&e]))?;
    let json: serde_json::Value = serde_json::from_str(&body).map_err(|e| trf("GitHub: {}", &[&e]))?;
    let release = parse_release(&json).ok_or_else(|| tr("GitHub вернул непонятный ответ"))?;
    Ok(is_newer(&release.version, CURRENT).then_some(release))
}

/// Папка установки, если плеер поставлен установщиком (рядом лежит `uninstall.exe`).
/// Для сборки из исходников — `None`: обновлять её установщиком нельзя.
pub fn install_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    dir.join(UNINSTALLER).is_file().then_some(dir)
}

/// Скачивает установщик в `%TEMP%\ZeroDB-update`, сообщает долю 0..1.
pub fn download(asset: &Asset, progress: &dyn Fn(f32)) -> Result<PathBuf, String> {
    let dir = std::env::temp_dir().join("ZeroDB-update");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    // имя файла — только из безопасных символов (не доверяем имени из ответа)
    let safe: String =
        asset.name.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')).collect();
    let dest = dir.join(if safe.is_empty() { "ZeroDB-Setup.exe".to_owned() } else { safe });
    let resp = agent(Duration::from_secs(3600)).get(&asset.url).call().map_err(|e| trf("загрузка: {}", &[&e]))?;
    let total = if asset.size > 0 {
        asset.size
    } else {
        resp.headers().get("content-length").and_then(|v| v.to_str().ok()).and_then(|v| v.parse().ok()).unwrap_or(0)
    };
    let mut reader = resp.into_body().into_reader();
    let part = dest.with_extension("part");
    let mut file = std::fs::File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
    let mut hasher = Sha256::new();
    let copied = copy_body(&mut reader, &mut file, &mut hasher, total, progress, &part);
    drop(file);
    // обрыв посреди загрузки — недокачанный файл не оставляем
    let got = match copied {
        Ok(n) => n,
        Err(msg) => {
            let _ = std::fs::remove_file(&part);
            return Err(msg);
        }
    };
    let fail = |msg: &str| {
        let _ = std::fs::remove_file(&part);
        Err(msg.to_owned())
    };
    if asset.size > 0 && got != asset.size {
        return fail(&tr("файл скачался не полностью"));
    }
    if let Some(expected) = &asset.sha256
        && !format!("{:x}", hasher.finalize()).eq_ignore_ascii_case(expected)
    {
        return fail(&tr("контрольная сумма не совпала"));
    }
    std::fs::rename(&part, &dest).map_err(|e| format!("{}: {e}", dest.display()))?;
    Ok(dest)
}

/// Переписывает тело ответа в `file` и считает SHA-256. Возвращает число байт.
fn copy_body(
    reader: &mut impl Read,
    file: &mut std::fs::File,
    hasher: &mut Sha256,
    total: u64,
    progress: &dyn Fn(f32),
    part: &std::path::Path,
) -> Result<u64, String> {
    let mut buf = vec![0u8; 256 * 1024];
    let mut got = 0u64;
    loop {
        let n = reader.read(&mut buf).map_err(|e| trf("загрузка прервана: {}", &[&e]))?;
        if n == 0 {
            return Ok(got);
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n]).map_err(|e| format!("{}: {e}", part.display()))?;
        got += n as u64;
        if total > 0 {
            progress((got as f64 / total as f64).min(1.0) as f32);
        }
    }
}

/// Установщик, который надо запустить после выхода из плеера.
static PENDING: Mutex<Option<(PathBuf, PathBuf)>> = Mutex::new(None);

/// Запомнить скачанный установщик: он запустится, когда плеер закроется.
pub fn set_pending(installer: PathBuf, dir: PathBuf) {
    *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = Some((installer, dir));
}

/// Запускает отложенный установщик (вызывается в самом конце `main`).
pub fn launch_pending() {
    let Some((installer, dir)) = PENDING.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
    if let Err(e) = launch(&installer, &dir) {
        log::error!("не удалось запустить установщик {}: {e}", installer.display());
    }
}

fn launch(installer: &Path, dir: &Path) -> std::io::Result<()> {
    std::process::Command::new(installer).arg("/update").arg("/dir").arg(dir).spawn().map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_version_hides_zero_patch_keeps_prerelease() {
        assert_eq!(display_version("2.0.0-preview"), "2.0-preview");
        assert_eq!(display_version("1.5.0"), "1.5");
        assert_eq!(display_version("1.4.2"), "1.4.2");
        assert_eq!(display_version("2.0.0-rc.1"), "2.0-rc.1");
        // Пробная 2.0 младше выпуска 2.0 и старше 1.5: обновление до 2.0 будет предложено.
        assert!(is_newer("2.0.0", "2.0.0-preview"));
        assert!(!is_newer("1.5.0", "2.0.0-preview"));
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(is_newer("v1.10.0", "1.9.9"));
        assert!(is_newer("1.3", "1.2.3"));
        assert!(!is_newer("1.2.3", "1.2.3"));
        assert!(!is_newer("1.2.2", "1.2.3"));
        assert!(!is_newer("garbage", "1.2.3"));
        assert!(is_newer("2.0.0-beta", "1.9.0"));
        assert!(is_newer("1.4.0", "1.4.0-rc.1"));
        assert!(!is_newer("1.4.0-rc.1", "1.4.0"));
        assert!(is_newer("1.4.0-rc.1", "1.3.0"));
    }

    #[test]
    fn release_json_is_parsed() {
        let hash = "a".repeat(64);
        let json = serde_json::json!({
            "tag_name": "v1.3.0",
            "html_url": "https://github.com/qunnoryda/ZeroDB/releases/tag/v1.3.0",
            "draft": false,
            "prerelease": false,
            "assets": [
                { "name": "notes.txt", "browser_download_url": "https://github.com/x/notes.txt", "size": 1 },
                { "name": "ZeroDB-Setup-1.3.0.exe", "size": 31000000, "digest": format!("sha256:{hash}"),
                  "browser_download_url": "https://github.com/qunnoryda/ZeroDB/releases/download/v1.3.0/ZeroDB-Setup-1.3.0.exe" }
            ]
        });
        let r = parse_release(&json).unwrap();
        assert_eq!(r.version, "1.3.0");
        let a = r.installer.unwrap();
        assert_eq!(a.name, "ZeroDB-Setup-1.3.0.exe");
        assert_eq!(a.size, 31_000_000);
        assert_eq!(a.sha256.as_deref(), Some(hash.as_str()));
    }

    #[test]
    fn prerelease_and_foreign_links_are_ignored() {
        let pre = serde_json::json!({ "tag_name": "v9.0.0", "prerelease": true, "assets": [] });
        assert!(parse_release(&pre).is_none());
        let foreign = serde_json::json!({ "tag_name": "v9.0.0", "assets": [
            { "name": "ZeroDB-Setup-9.0.0.exe", "browser_download_url": "https://evil.example/x.exe", "size": 5 }
        ]});
        assert!(parse_release(&foreign).unwrap().installer.is_none());
    }

    /// Настоящий выпуск с GitHub: разбор, загрузка установщика и сверка SHA-256.
    /// `cargo test -p app-slint live_release -- --ignored`
    #[test]
    #[ignore]
    fn live_release_downloads_and_verifies() {
        let body = agent(Duration::from_secs(30)).get(LATEST_URL).call().unwrap().into_body().read_to_string().unwrap();
        let r = parse_release(&serde_json::from_str(&body).unwrap()).unwrap();
        let asset = r.installer.expect("в выпуске есть установщик");
        assert!(asset.sha256.is_some(), "GitHub сообщил SHA-256");
        let path = download(&asset, &|_| {}).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), asset.size);
        let _ = std::fs::remove_file(path);
    }
}
