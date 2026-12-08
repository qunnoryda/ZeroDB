# Установка «Домашней фонотеки» для текущего пользователя:
# собирает release, копирует exe в %LOCALAPPDATA%\Programs\Phonotheque
# и создаёт ярлыки на рабочем столе и в меню «Пуск».
# Повторный запуск обновляет установленную версию.
param([switch]$NoBuild)
$ErrorActionPreference = 'Stop'

$repo = Split-Path -Parent $PSScriptRoot
if (-not $NoBuild) {
    Push-Location $repo
    cargo build --release -p app-slint -p adapter-ytdlp
    if ($LASTEXITCODE -ne 0) { throw "сборка не удалась" }
    Pop-Location
}

$src = Join-Path $repo 'target\release\phonotheque.exe'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\Phonotheque'
New-Item -ItemType Directory -Force $dir | Out-Null
$running = Get-Process phonotheque -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -eq (Join-Path $dir 'phonotheque.exe') }
$running | Stop-Process -Force
# exe освобождается не сразу после Stop-Process: ждём, иначе Copy-Item падает «файл занят».
$running | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
# Даже после выхода процесса exe бывает занят ещё секунду-две (антивирус досматривает файл): повторяем.
for ($try = 1; ; $try++) {
    try {
        Copy-Item $src (Join-Path $dir 'phonotheque.exe') -Force -ErrorAction Stop
        break
    } catch {
        if ($try -ge 20) { throw }
        Start-Sleep -Milliseconds 500
    }
}
$exe = Join-Path $dir 'phonotheque.exe'

# Адаптер YouTube/SoundCloud (если его поставил установщик): обновляем вместе с плеером.
$adapterDir = Join-Path $dir 'adapters\ytdlp'
$adapterSrc = Join-Path $repo 'target\release\zerodb-ytdlp.exe'
if ((Test-Path $adapterDir) -and (Test-Path $adapterSrc)) {
    Copy-Item $adapterSrc (Join-Path $adapterDir 'zerodb-ytdlp.exe') -Force
    Write-Host "Адаптер: $(Join-Path $adapterDir 'zerodb-ytdlp.exe')"
}

$shell = New-Object -ComObject WScript.Shell
$targets = @(
    [Environment]::GetFolderPath('Desktop'),
    (Join-Path ([Environment]::GetFolderPath('Programs')) '')
)
foreach ($t in $targets) {
    # Плеер переименован в ZeroDB: старый ярлык убираем.
    $old = Join-Path $t 'Домашняя фонотека.lnk'
    if (Test-Path $old) { Remove-Item $old -Force }
    $lnk = $shell.CreateShortcut((Join-Path $t 'ZeroDB.lnk'))
    $lnk.TargetPath = $exe
    $lnk.WorkingDirectory = $dir
    $lnk.IconLocation = "$exe,0"
    $lnk.Description = 'ZeroDB — музыкальный плеер'
    $lnk.Save()
    Write-Host "Ярлык: $($lnk.FullName)"
}
Write-Host "Установлено: $exe"
