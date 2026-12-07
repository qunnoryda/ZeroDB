fn main() {
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent".into())
        .embed_resources(slint_build::EmbedResourcesKind::EmbedFiles);
    slint_build::compile_with_config("ui/app.slint", config).expect("compile UI");

    // Иконка exe: компилируем .rc только для Windows-целей (проверяем целевую ОС, а не хост сборки).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=assets/app-icon/app.rc");
        println!("cargo:rerun-if-changed=assets/app-icon/icon.ico");
        embed_resource::compile("assets/app-icon/app.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("embed app icon resource");
    }
}
