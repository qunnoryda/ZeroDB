# Установка «Домашней фонотеки» для текущего пользователя:
# собирает release, копирует exe в %LOCALAPPDATA%\Programs\Phonotheque
# и создаёт ярлыки на рабочем столе и в меню «Пуск».
# Повторный запуск обновляет установленную версию.
param([switch]$NoBuild)
$ErrorActionPreference = 'Stop'

$repo = Split-Path -Parent $PSScriptRoot
if (-not $NoBuild) {
    Push-Location $repo
    cargo build --release -p app-slint
    if ($LASTEXITCODE -ne 0) { throw "сборка не удалась" }
    Pop-Location
}

$src = Join-Path $repo 'target\release\phonotheque.exe'
$dir = Join-Path $env:LOCALAPPDATA 'Programs\Phonotheque'
New-Item -ItemType Directory -Force $dir | Out-Null
Get-Process phonotheque -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -eq (Join-Path $dir 'phonotheque.exe') } |
    Stop-Process -Force
Copy-Item $src (Join-Path $dir 'phonotheque.exe') -Force
$exe = Join-Path $dir 'phonotheque.exe'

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
