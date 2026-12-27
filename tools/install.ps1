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
    # Однофайловый yt-dlp меняем на распакованный: он запускается на секунду быстрее. Без сети остаётся прежний.
    if (-not (Test-Path (Join-Path $adapterDir 'yt-dlp-*\yt-dlp.exe'))) {
        & (Join-Path $adapterDir 'zerodb-ytdlp.exe') --install-ytdlp | Out-Null
        if ($LASTEXITCODE -eq 0) { Write-Host 'yt-dlp: установлен распакованный' }
        else { Write-Warning 'yt-dlp не обновлён, работает прежний' }
    }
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
    # значок по номеру ресурса (-1), а не по порядку (0): кеш Windows помнит старую иконку под «exe,0»
    $lnk.IconLocation = "$exe,-1"
    $lnk.Description = 'ZeroDB — музыкальный плеер'
    $lnk.Save()
    Write-Host "Ярлык: $($lnk.FullName)"
}
# Свои ярлыки пользователя на плеер (например, с ключом --size): тоже на значок по номеру ресурса,
# иначе панель задач показывает прежнюю иконку из кеша Windows.
foreach ($t in $targets) {
    Get-ChildItem -LiteralPath $t -Filter *.lnk -ErrorAction SilentlyContinue | ForEach-Object {
        $l = $shell.CreateShortcut($_.FullName)
        if ($l.TargetPath -eq $exe -and $l.IconLocation -ne "$exe,-1") {
            $l.IconLocation = "$exe,-1"
            $l.Save()
            Write-Host "Значок ярлыка: $($_.FullName)"
        }
    }
}
$ie4 = Join-Path $env:WINDIR 'System32\ie4uinit.exe'
if (Test-Path $ie4) { & $ie4 -show }
# «Открыть с помощью ZeroDB» для аудиофайлов (как в установщике, HKCU, программа по умолчанию не меняется).
# Ключи только создаются, если их нет: New-Item -Force стёр бы чужие значения (например, в OpenWithProgids).
function New-KeyIfMissing([string]$Key) {
    if (-not (Test-Path -LiteralPath $Key)) { New-Item -Path $Key -Force | Out-Null }
}
$classes = 'HKCU:\Software\Classes'
$command = "`"$exe`" `"%1`""
$prog = "$classes\ZeroDB.Audio"
$app = "$classes\Applications\phonotheque.exe"
foreach ($k in "$prog\shell\open\command", "$prog\DefaultIcon", "$app\shell\open\command", "$app\SupportedTypes") {
    New-KeyIfMissing $k
}
Set-ItemProperty -LiteralPath $prog -Name '(default)' -Value 'Аудиофайл'
Set-ItemProperty -LiteralPath "$prog\DefaultIcon" -Name '(default)' -Value "`"$exe`",0"
Set-ItemProperty -LiteralPath "$prog\shell\open\command" -Name '(default)' -Value $command
Set-ItemProperty -LiteralPath "$app\shell\open\command" -Name '(default)' -Value $command
Set-ItemProperty -LiteralPath $app -Name 'FriendlyAppName' -Value 'ZeroDB'
foreach ($ext in 'mp3','flac','m4a','mp4','aac','ogg','oga','opus','wav','aif','aiff','alac') {
    Set-ItemProperty -LiteralPath "$app\SupportedTypes" -Name ".$ext" -Value ''
    $owp = "$classes\.$ext\OpenWithProgids"
    New-KeyIfMissing $owp
    Set-ItemProperty -LiteralPath $owp -Name 'ZeroDB.Audio' -Value ''
}
# Ссылки на комнаты zerodb:// и запуск из Discord (как в установщике, URL_SCHEMES).
foreach ($scheme in 'zerodb', 'discord-1579987821387718820') {
    $s = "$classes\$scheme"
    foreach ($k in "$s\shell\open\command", "$s\DefaultIcon") { New-KeyIfMissing $k }
    Set-ItemProperty -LiteralPath $s -Name '(default)' -Value 'URL:ZeroDB'
    Set-ItemProperty -LiteralPath $s -Name 'URL Protocol' -Value ''
    Set-ItemProperty -LiteralPath "$s\DefaultIcon" -Name '(default)' -Value "`"$exe`",0"
    Set-ItemProperty -LiteralPath "$s\shell\open\command" -Name '(default)' -Value $command
}
Write-Host 'Открыть с помощью: ZeroDB зарегистрирован для аудиофайлов'
Write-Host "Установлено: $exe"
