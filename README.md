<div align="center">

# ZeroDB

**Музыкальный плеер для Windows: своя фонотека, плейлисты, тексты песен и сетевые источники в одном окне.**

[![Release](https://img.shields.io/github/v/release/qunnoryda/ZeroDB?label=%D0%B2%D0%B5%D1%80%D1%81%D0%B8%D1%8F)](https://github.com/qunnoryda/ZeroDB/releases/latest)
![Windows](https://img.shields.io/badge/Windows-10%20%7C%2011-0078D6?logo=windows)
![Rust](https://img.shields.io/badge/Rust-2024-orange?logo=rust)
[![License: GPL v3](https://img.shields.io/badge/license-GPL--3.0-blue)](LICENSE)

[**Скачать установщик**](https://github.com/qunnoryda/ZeroDB/releases/latest) · [Что нового](CHANGELOG.md) · [Сборка из исходников](#сборка-из-исходников)

</div>

---

## Возможности

- **Своя фонотека.** Добавьте папки с музыкой — ZeroDB просканирует теги и обложки, разложит всё по трекам, альбомам и исполнителям. Быстрый поиск по всей библиотеке (Ctrl+K).
- **Форматы:** FLAC, MP3, AAC/M4A, ALAC, Ogg Vorbis, Opus, WAV. Воспроизведение без пауз между треками (gapless) и ReplayGain.
- **Главная:** недавние плейлисты, любимые исполнители, лайкнутые и недавно прослушанные песни.
- **Страница исполнителя из интернета:** фото, популярные треки, последние релизы и альбомы из каталога Deezer — их можно слушать прямо со страницы.
- **Плейлисты:** создание, перетаскивание строк, отмена удаления (Ctrl+Z), экспорт в M3U8.
- **Импорт плейлистов:** M3U/M3U8, XSPF, CSV из Spotify (через Exportify или TuneMyMusic) — с сопоставлением треков с вашей фонотекой.
- **Тексты песен** из нескольких источников сразу (LRCLIB, Genius, NetEase, lyrics.ovh), в том числе синхронные.
- **«Сейчас играет»:** большой экран на фоне размытой обложки, синхронный текст с подсветкой строки «караоке» и громкость, а сбоку окна — компактная панель с обложкой и текстом песни.
- **Альбомы:** поиск альбомов в фонотеке и каталоге Deezer, сохранение понравившихся релизов в «Избранное».
- **Обложки и метаданные** из MusicBrainz, Cover Art Archive, Deezer, iTunes.
- **Сетевые источники:** Jamendo, Internet Archive, Audius, свой сервер Subsonic/Navidrome.
- **YouTube, YouTube Music, SoundCloud и Deezer** — через необязательный адаптер на основе [yt-dlp](https://github.com/yt-dlp/yt-dlp) (ставится галочкой в установщике). YouTube Music — только песни, с альбомом и обложкой; Deezer — поиск по каталогу и импорт плейлистов по ссылке, звук подбирается на YouTube.
- **Воспроизведение:** скорость 0,5–2× с сохранением тона, кроссфейд, таймер сна, выбор устройства вывода.
- **Эквалайзер** на 10 полос с пресетами, **мини-плеер** поверх окон.
- **Трей:** закрытие окна оставляет музыку играть, у значка — маленький плеер с громкостью. Управление с медиаклавиш и из системного окна Windows.
- **История прослушиваний** по реальному времени игры, избранное.
- **Статус в Discord** («Слушает» с обложкой) и **обновление из самого приложения**.

## Установка

1. Скачайте `ZeroDB-Setup-1.4.5.exe` со страницы [Releases](https://github.com/qunnoryda/ZeroDB/releases/latest).
2. Запустите и пройдите мастер. Права администратора не нужны — программа ставится для текущего пользователя в `%LOCALAPPDATA%\Programs\Phonotheque`.
3. Чтобы обновиться, просто запустите установщик новой версии: если ZeroDB открыт, установщик сам его закроет. Фонотека и настройки сохраняются.

> Windows SmartScreen может предупредить о неизвестном издателе — установщик не подписан. Нажмите «Подробнее» → «Выполнить в любом случае».

Удаление — через «Параметры → Приложения» или `uninstall.exe` в папке программы. Фонотека (`%LOCALAPPDATA%\Phonotheque`) удаляется только по отдельной галочке.

### Параметры установщика

| Параметр | Что делает |
|---|---|
| `/silent` | установка без окон |
| `/dir <папка>` | своя папка установки |
| `/no-integration` | без ярлыков и записи в «Приложениях» |
| `/adapters` | вместе с адаптером YouTube и SoundCloud (скачивает yt-dlp и deno) |
| `/uninstall` | удаление |

## Сборка из исходников

Нужны Windows 10/11 и [Rust](https://rustup.rs) (stable, edition 2024).

```powershell
git clone https://github.com/qunnoryda/ZeroDB.git
cd ZeroDB
cargo run --release -p app-slint        # запустить плеер
cargo test --workspace                  # тесты
pwsh -File tools/build-installer.ps1    # собрать установщик в dist\
```

## Устройство

Написан на Rust, интерфейс — [Slint](https://slint.dev), звук — symphonia → rubato → cpal, база — SQLite с FTS5.

| Крейт | Что внутри |
|---|---|
| `crates/app-slint` | интерфейс (`ui/*.slint`), презентер, трей, мини-плеер |
| `crates/core` | ядро: очередь, плеер, загрузка обложек и текстов, поиск по источникам |
| `crates/core-model` | контракт ядро ↔ интерфейс |
| `crates/audio` | аудиодвижок, gapless, ReplayGain, эквалайзер |
| `crates/storage` | SQLite, миграции, полнотекстовый поиск, плейлисты |
| `crates/providers` | сканер папок, миниатюры обложек |
| `crates/metadata` | MusicBrainz, Cover Art Archive, Deezer, iTunes, LRCLIB, сопоставление треков |
| `crates/sources` | Subsonic/Navidrome, Jamendo, Internet Archive, Audius |
| `crates/playlist-io` | M3U/M3U8, XSPF, CSV, кодировки |
| `crates/transfer` | менеджер загрузок и кеш |
| `crates/adapter-host`, `crates/adapter-ytdlp` | внешние адаптеры YouTube, SoundCloud и Deezer |
| `crates/installer` | мастер установки `zerodb-setup.exe` |

Протокол внешних адаптеров — [`docs/adapters.md`](docs/adapters.md).

## Авторы

- **[qunnoryda](https://github.com/qunnoryda)** — автор идеи, владелец проекта, решения по функциям и дизайну.
- **[Claude](https://claude.ai)** (Anthropic) — соавтор: код, тесты, установщик, документация.

## Конфиденциальность

Аккаунт ZeroDB необязателен. Что хранится в облаке и как удалить данные — [Политика конфиденциальности](PRIVACY.md) ([Privacy Policy](PRIVACY.md#zerodb-privacy-policy)). Условия — [Условия использования](TERMS.md) ([Terms of Service](TERMS.md#zerodb-terms-of-service)).

## Лицензия

[GNU GPL v3.0 или новее](LICENSE). В `vendor/` лежат пропатченные копии крейтов symphonia (см. [`vendor/PATCHES.md`](vendor/PATCHES.md)) под их собственной лицензией.

Адаптер YouTube/SoundCloud использует сторонние программы yt-dlp и deno, которые скачиваются с их официальных страниц на GitHub. Ответственность за соблюдение условий сервисов лежит на пользователе.
