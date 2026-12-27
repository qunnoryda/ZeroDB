# Собирает установщик ZeroDB: release-плеер и адаптер YouTube/SoundCloud встраиваются в zerodb-setup.exe
# (yt-dlp и deno установщик скачивает сам, если пользователь отметит галочку).
# Результат: dist\ZeroDB-Setup-<версия>.exe (ставит для текущего пользователя, без прав администратора).
# -PlayerOnly собирает плеер и адаптер с теми же флагами для последующей упаковки.
# -Compact выбирает профиль compact и для отдельной сборки, и для упаковки.
param([switch]$PlayerOnly, [switch]$Compact)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
Push-Location $repo
# Пути сборки (папка пользователя, реестр cargo, папка репозитория) не должны попасть в exe:
# rustc вшивает их в сообщения о панике. Подменяем на нейтральные; при совпадении побеждает последний.
$homeDir = $env:USERPROFILE
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $homeDir '.cargo' }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $homeDir '.rustup' }
$remap = @(
    "--remap-path-prefix=$homeDir=/home",
    "--remap-path-prefix=$cargoHome=/cargo",
    "--remap-path-prefix=$rustupHome=/rustup",
    "--remap-path-prefix=$repo=/zerodb"
)
$env:CARGO_ENCODED_RUSTFLAGS = $remap -join [char]0x1f
# То же для C-кода (aws-lc-sys под rustls вшивает __FILE__): MSVC обрезает префикс папки пользователя.
$env:CFLAGS = "/d1trimfile:$homeDir\"
try {
    $profileName = if ($Compact) { 'compact' } else { 'release' }
    cargo build --profile $profileName -p app-slint -p adapter-ytdlp
    if ($LASTEXITCODE -ne 0) { throw "сборка плеера или адаптера не удалась" }
    if ($PlayerOnly) { return }
    $env:ZERODB_PAYLOAD = Join-Path $repo "target\$profileName\phonotheque.exe"
    $env:ZERODB_ADAPTER = Join-Path $repo "target\$profileName\zerodb-ytdlp.exe"
    cargo build --profile installer -p installer
    if ($LASTEXITCODE -ne 0) { throw "сборка установщика не удалась" }
    $version = (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).packages |
        Where-Object name -eq 'installer' | Select-Object -ExpandProperty version
    New-Item -ItemType Directory -Force (Join-Path $repo 'dist') | Out-Null
    # Имя для людей: 2.0.0-preview -> 2.0-preview, 1.5.0 -> 1.5 (как в программе).
    $shown = $version -replace '^(\d+\.\d+)\.0(?=$|-)', '$1'
    $out = Join-Path $repo "dist\ZeroDB-Setup-$shown.exe"
    Copy-Item (Join-Path $repo 'target\installer\zerodb-setup.exe') $out -Force
    $mb = [math]::Round((Get-Item $out).Length / 1MB, 1)
    Write-Host "Установщик: $out ($mb МБ)"
} finally {
    Remove-Item Env:ZERODB_PAYLOAD -ErrorAction SilentlyContinue
    Remove-Item Env:ZERODB_ADAPTER -ErrorAction SilentlyContinue
    Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
    Remove-Item Env:CFLAGS -ErrorAction SilentlyContinue
    Pop-Location
}
