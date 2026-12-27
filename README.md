<div align="center">

<img src="docs/images/icon.png" width="112" alt="Иконка ZeroDB">

# ZeroDB

**Музыкальный плеер для Windows: своя фонотека, музыка из сети, тексты песен и «Моя волна» в одном окне.**<br>
Коллекция, миксы и очередь — общие с телефоном.

[![Версия](https://img.shields.io/github/v/release/qunnoryda/ZeroDB?label=%D0%B2%D0%B5%D1%80%D1%81%D0%B8%D1%8F&color=F0A48D&style=flat-square)](https://github.com/qunnoryda/ZeroDB/releases/latest)
![Windows 10 и 11](https://img.shields.io/badge/Windows-10%20%7C%2011-1D1D1F?style=flat-square)
[![Android](https://img.shields.io/badge/Android-8.0%2B-1D1D1F?style=flat-square&logo=android&logoColor=white)](https://github.com/qunnoryda/ZeroDB-android)
![Rust](https://img.shields.io/badge/Rust-2024-1D1D1F?style=flat-square&logo=rust&logoColor=white)
[![Лицензия GPL-3.0](https://img.shields.io/badge/%D0%BB%D0%B8%D1%86%D0%B5%D0%BD%D0%B7%D0%B8%D1%8F-GPL--3.0-1D1D1F?style=flat-square)](LICENSE)

[**Скачать для Windows**](https://github.com/qunnoryda/ZeroDB/releases/latest) · [**ZeroDB для Android**](https://github.com/qunnoryda/ZeroDB-android) · [Что нового](CHANGELOG.md) · [Сборка из исходников](#сборка-из-исходников)

</div>

<p align="center">
  <img src="docs/images/home.png" width="100%" alt="Главная: «Моя волна» и миксы">
</p>
<p align="center">
  <img src="docs/images/now-playing.png" width="49%" alt="Сейчас играет: обложка и текст песни">
  <img src="docs/images/favorites.png" width="49%" alt="Избранное">
</p>

## Возможности

### Слушать

- **«Моя волна»** — бесконечный поток под ваш вкус. Можно выбрать занятие, настроение, знакомое или новое; лайки, пропуски и дослушанные песни меняют его на ходу.
- **Миксы для вас** — микс дня, по исполнителям и песням, для времени суток, «Открытия» и «Из прошлого». Есть радио по треку и исполнителю.
- **Тексты песен** — идут за голосом по словам там, где слова размечены по времени. Щелчок по строке перематывает песню.
- **Звук** — без пауз между треками, ReplayGain, эквалайзер на 10 полос, кроссфейд, скорость 0,5–2× с сохранением тона, таймер сна.

### Собирать

- **Своя фонотека** — FLAC, MP3, AAC/M4A, ALAC, Ogg Vorbis, Opus и WAV с тегами и обложками.
- **Музыка из сети** — Jamendo, Internet Archive, Audius и свой сервер Subsonic/Navidrome. YouTube, YouTube Music, SoundCloud и Deezer — через необязательный адаптер на основе [yt-dlp](https://github.com/yt-dlp/yt-dlp); звук для треков Deezer подбирается на YouTube.
- **Плейлисты** — обычные и умные, импорт из M3U/M3U8, XSPF, CSV (Spotify через Exportify или TuneMyMusic) и по ссылке, экспорт в M3U8.
- **История и статистика** — что, когда и сколько вы слушали, с отбором по дням, времени суток и источнику.

### Вместе и на всех устройствах

- **Один проигрыватель на аккаунт** — видно, что играет на другом устройстве, музыкой можно управлять отсюда и перенести её сюда с того же места.
- **Слушать вместе** — комната по ссылке или коду: у всех играет одно и то же. Нужен вход в аккаунт.
- **Интеграции** — статус и приглашения в Discord, ListenBrainz, медиаклавиши, кнопки на панели задач, трей и мини-плеер.

Интерфейс — на русском и английском, в светлой и тёмной теме.

## ZeroDB на телефоне

У ZeroDB теперь есть мобильная версия — **[ZeroDB для Android](https://github.com/qunnoryda/ZeroDB-android)**. Войдите в один аккаунт на компьютере и телефоне, и общими станут:

| | |
|---|---|
| **Коллекция** | плейлисты, избранное, сохранённые альбомы и история |
| **Подборки** | «Моя волна», миксы и отметки «Не нравится» |
| **Воспроизведение** | пульт для другого устройства и перенос музыки вместе с очередью |

Сами музыкальные файлы в облако не отправляются: каждое устройство берёт трек у себя или в сети.

## Установка

1. Скачайте `ZeroDB-Setup-2.0.exe` со страницы [Releases](https://github.com/qunnoryda/ZeroDB/releases/latest).
2. Запустите и пройдите мастер. Права администратора не нужны.
3. Для музыки с YouTube, SoundCloud и Deezer отметьте в мастере галочку адаптера.

Обновления ZeroDB предлагает сам. Можно и просто запустить новый установщик поверх старой версии: фонотека и настройки сохранятся.

> [!NOTE]
> Установщик не подписан, поэтому SmartScreen может предупредить о неизвестном издателе. Нажмите «Подробнее» → «Выполнить в любом случае».

<details>
<summary><b>Удаление, папки и параметры установщика</b></summary>

<br>

Программа ставится для текущего пользователя в `%LOCALAPPDATA%\Programs\Phonotheque`. Удалить её можно через «Параметры → Приложения» или `uninstall.exe` в этой папке. Фонотека (`%LOCALAPPDATA%\Phonotheque`) удаляется только по отдельной галочке.

| Параметр | Что делает |
|---|---|
| `/silent` | установка без окон |
| `/dir <папка>` | своя папка установки |
| `/no-integration` | без ярлыков и записи в «Приложениях» |
| `/adapters` | вместе с адаптером YouTube и SoundCloud (скачивает yt-dlp и deno) |
| `/uninstall` | удаление |

</details>

## Сборка из исходников

Нужны Windows 10/11 и [Rust](https://rustup.rs) (stable, edition 2024).

```powershell
git clone https://github.com/qunnoryda/ZeroDB.git
cd ZeroDB
cargo run --release -p app-slint        # запустить плеер
cargo test --workspace                  # тесты
pwsh -File tools/build-installer.ps1    # собрать установщик в dist\
```

<details>
<summary><b>Как устроен проект</b></summary>

<br>

Интерфейс — [Slint](https://slint.dev), звук — symphonia → rubato → cpal, база — SQLite с FTS5.

| Крейт | Что внутри |
|---|---|
| `crates/app-slint` | интерфейс (`ui/*.slint`), презентер, трей, мини-плеер |
| `crates/core` | ядро: очередь, плеер, волна и миксы, комнаты, поиск по источникам |
| `crates/core-model` | контракт ядро ↔ интерфейс |
| `crates/cloud` | аккаунт, синхронизация и связь между устройствами |
| `crates/audio` | аудиодвижок, gapless, ReplayGain, эквалайзер |
| `crates/storage` | SQLite, миграции, полнотекстовый поиск, плейлисты |
| `crates/providers` | сканер папок, миниатюры обложек |
| `crates/metadata` | обложки, тексты и сведения о треках, сопоставление |
| `crates/sources` | Subsonic/Navidrome, Jamendo, Internet Archive, Audius |
| `crates/playlist-io` | M3U/M3U8, XSPF, CSV, кодировки |
| `crates/transfer` | менеджер загрузок и кеш |
| `crates/adapter-host`, `crates/adapter-ytdlp` | внешние адаптеры YouTube, SoundCloud и Deezer |
| `crates/installer` | мастер установки |
| `server/supabase` | схема облачной базы |

Свой источник музыки можно подключить внешней программой: [протокол адаптеров](docs/adapters.md).

</details>

## Конфиденциальность

Аккаунт необязателен: без него всё хранится только на вашем компьютере. Что попадает в облако и как удалить данные — в [Политике конфиденциальности](PRIVACY.md) ([English](PRIVACY.md#zerodb-privacy-policy)). Ещё есть [Условия использования](TERMS.md) ([English](TERMS.md#zerodb-terms-of-service)).

## Авторы

- **[qunnoryda](https://github.com/qunnoryda)** — автор идеи, владелец проекта, решения по функциям и дизайну.
- **[Claude](https://claude.ai)** (Anthropic) — соавтор: код, тесты, установщик, документация.

## Лицензия

[GNU GPL v3.0 или новее](LICENSE). В `vendor/` лежат изменённые копии сторонних крейтов под их собственными лицензиями: [список и причины правок](vendor/PATCHES.md).

Адаптер использует сторонние программы yt-dlp и deno, которые скачиваются с их официальных страниц на GitHub. Ответственность за соблюдение условий сервисов лежит на пользователе.
