# Собирает установщик ZeroDB: release-плеер и адаптер YouTube/SoundCloud встраиваются в zerodb-setup.exe
# (yt-dlp и deno установщик скачивает сам, если пользователь отметит галочку).
# Результат: dist\ZeroDB-Setup-<версия>.exe (ставит для текущего пользователя, без прав администратора).
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
Push-Location $repo
try {
    cargo build --release -p app-slint -p adapter-ytdlp
    if ($LASTEXITCODE -ne 0) { throw "сборка плеера или адаптера не удалась" }
    $env:ZERODB_PAYLOAD = Join-Path $repo 'target\release\phonotheque.exe'
    $env:ZERODB_ADAPTER = Join-Path $repo 'target\release\zerodb-ytdlp.exe'
    cargo build --profile installer -p installer
    if ($LASTEXITCODE -ne 0) { throw "сборка установщика не удалась" }
    $version = (cargo metadata --format-version 1 --no-deps | ConvertFrom-Json).packages |
        Where-Object name -eq 'installer' | Select-Object -ExpandProperty version
    New-Item -ItemType Directory -Force (Join-Path $repo 'dist') | Out-Null
    $out = Join-Path $repo "dist\ZeroDB-Setup-$version.exe"
    Copy-Item (Join-Path $repo 'target\installer\zerodb-setup.exe') $out -Force
    $mb = [math]::Round((Get-Item $out).Length / 1MB, 1)
    Write-Host "Установщик: $out ($mb МБ)"
} finally {
    Remove-Item Env:ZERODB_PAYLOAD -ErrorAction SilentlyContinue
    Remove-Item Env:ZERODB_ADAPTER -ErrorAction SilentlyContinue
    Pop-Location
}
