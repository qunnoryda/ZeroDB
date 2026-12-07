//! Встраивает собранный плеер в установщик.
//!
//! Плеер — из `ZERODB_PAYLOAD`, адаптер YouTube/SoundCloud — из `ZERODB_ADAPTER` (их задаёт
//! `tools/build-installer.ps1`). Без переменной файл не встраивается, и установщик
//! собирается пустым и при запуске сообщает об этом: так обычная сборка воркспейса не сжимает
//! 40 МБ плеера каждый раз.
use std::path::PathBuf;

/// Файл из переменной окружения `var` → `out`, сжатый deflate (без переменной — пустой).
fn embed(var: &str, out: &std::path::Path) {
    println!("cargo:rerun-if-env-changed={var}");
    let src = std::env::var_os(var).map(PathBuf::from);
    if let Some(p) = &src {
        println!("cargo:rerun-if-changed={}", p.display());
    }
    let bytes = match &src {
        Some(p) => std::fs::read(p).unwrap_or_else(|e| panic!("{var} {}: {e}", p.display())),
        None => Vec::new(),
    };
    let packed = if bytes.is_empty() { bytes } else { miniz_oxide::deflate::compress_to_vec(&bytes, 9) };
    std::fs::write(out, packed).expect("write payload");
}

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    embed("ZERODB_PAYLOAD", &out_dir.join("payload.bin"));
    embed("ZERODB_ADAPTER", &out_dir.join("adapter.bin"));

    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/wizard.slint", config).expect("compile wizard UI");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=installer.rc");
        embed_resource::compile("installer.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("embed installer icon");
    }
}
