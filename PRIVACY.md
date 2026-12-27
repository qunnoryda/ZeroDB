# Политика конфиденциальности ZeroDB

*Действует с 12 декабря 2026 года. [English version below](#zerodb-privacy-policy).*

ZeroDB — настольный музыкальный плеер для Windows с открытым исходным кодом ([github.com/qunnoryda/ZeroDB](https://github.com/qunnoryda/ZeroDB)). Эта страница объясняет, какие данные программа хранит и куда их передаёт.

## Без аккаунта

Аккаунт необязателен. Без него всё хранится только на вашем компьютере (папка `%LOCALAPPDATA%\Phonotheque`): фонотека, плейлисты, избранное, история прослушиваний, настройки. ZeroDB не собирает статистику использования, не показывает рекламу и не отправляет разработчикам никаких сведений о вас.

## С аккаунтом ZeroDB

Если вы входите в аккаунт (по почте и паролю, через Google или через GitHub), в облаке ZeroDB хранится:

- **данные входа:** адрес почты и идентификатор пользователя. Пароль хранится только в виде хеша на стороне сервиса входа. При входе через Google или GitHub сервис передаёт ZeroDB вашу почту, имя и ссылку на фото профиля — других данных из вашего аккаунта Google или GitHub программа не запрашивает;
- **профиль:** имя, которое вы задали, и аватарка (уменьшенная до 256×256 картинка), если вы её поставили;
- **коллекция для синхронизации между вашими устройствами:** плейлисты и их состав, избранное, история прослушиваний, сохранённые альбомы, часть настроек (тема, эквалайзер, скорость, кроссфейд и т. п.), миксы дня, настройки, ближайшие и последние сыгранные треки «Моей волны», реакции на треки волны и радио (дослушан, пропущен, лайк, «Не нравится», сколько прослушано), а также названия треков, исполнителей и альбомов, на которые эти списки ссылаются;
- **устройства:** название компьютера или телефона, тип системы и время последнего подключения — чтобы показывать список ваших устройств в сети. Видите его только вы.
- **комната «Слушать вместе»**, пока вы в ней: ваше имя в ZeroDB (не почта), что играет и следующие треки. Видят это только участники комнаты; на сервере ничего не сохраняется. Если включён статус Discord, участники могут отправлять приглашения в комнату через Discord; для этого Discord получает код комнаты.

Сами музыкальные файлы, пути к папкам и содержимое вашего компьютера в облако не отправляются никогда.

На компьютере токен входа хранится в Диспетчере учётных данных Windows, почта и имя — в папке данных программы.

### Где хранятся данные

Облако ZeroDB работает на [Supabase](https://supabase.com). Данные защищены правилами доступа: каждый пользователь может читать и менять только свои записи, аватарки лежат в закрытом хранилище. Данные не продаются и не передаются третьим лицам, кроме Supabase как поставщика хостинга.

### Удаление данных

- **Выйти из аккаунта** можно на странице «Профиль»: вход и аватарка удаляются с этого компьютера, коллекция на компьютере остаётся.
- **Удалить аккаунт и все данные в облаке** можно по запросу: откройте [issue на GitHub](https://github.com/qunnoryda/ZeroDB/issues) с заголовком «Удалить аккаунт». Почту в тексте issue не пишите — мы свяжемся, чтобы подтвердить, что аккаунт ваш. После удаления аккаунта из облака удаляются профиль, аватарка и вся синхронизированная коллекция.

## Сетевые сервисы, которые использует программа

Чтобы находить обложки, тексты песен и сведения об исполнителях, искать и воспроизводить музыку из сети, ZeroDB обращается к сторонним сервисам: MusicBrainz, Cover Art Archive, Deezer, iTunes, LRCLIB, Genius, NetEase, lyrics.ovh, а также к источникам, которые вы подключили сами (Navidrome/Subsonic, Jamendo, Internet Archive, Audius, YouTube и SoundCloud через yt-dlp). Им передаются только поисковые запросы — названия треков, исполнителей и альбомов. Загрузку сведений из интернета можно выключить в настройках.

Скробблинг в ListenBrainz и статус в Discord работают, только если вы их включили. Проверка обновлений обращается к GitHub.

## Изменения

Если политика изменится, новая версия появится на этой странице с новой датой. Вопросы — в [issues на GitHub](https://github.com/qunnoryda/ZeroDB/issues).

---

# ZeroDB Privacy Policy

*Effective December 12, 2026.*

ZeroDB is an open-source desktop music player for Windows ([github.com/qunnoryda/ZeroDB](https://github.com/qunnoryda/ZeroDB)). This page explains what data the app stores and where it sends it.

## Without an account

An account is optional. Without one, everything stays on your computer only (the `%LOCALAPPDATA%\Phonotheque` folder): your library, playlists, favorites, listening history and settings. ZeroDB does not collect usage statistics, show ads, or send any information about you to the developers.

## With a ZeroDB account

If you sign in (with email and password, Google, or GitHub), the ZeroDB cloud stores:

- **sign-in data:** your email address and user ID. Passwords are stored only as a hash by the sign-in service. When you sign in with Google or GitHub, the provider shares your email, name and profile picture URL with ZeroDB; the app requests no other data from your Google or GitHub account;
- **profile:** the display name you set and your avatar (a picture resized to 256×256), if you set one;
- **your collection, synced between your devices:** playlists and their contents, favorites, listening history, saved albums, some settings (theme, equalizer, speed, crossfade, etc.), the mixes of the day, the settings and next tracks of My wave, reactions to wave and radio tracks (finished, skipped, liked, disliked), and the titles of tracks, artists and albums these lists refer to;
- **devices:** the name of your computer or phone, its system type and the time it last connected, used to show the list of your devices that are online. Only you can see it.
- **a “Listen together” room**, while you are in it: your ZeroDB name (not your email), what is playing and the next tracks. Only people in the room see this, and the server keeps none of it. If Discord status is on, people in the room can send invites through Discord; for that, Discord receives the room code.

Your music files, folder paths and anything else on your computer are never uploaded.

On your computer, the sign-in token is stored in Windows Credential Manager; your email and name are stored in the app's data folder.

### Where data is stored

The ZeroDB cloud runs on [Supabase](https://supabase.com). Data is protected by access rules: each user can read and change only their own records, and avatars are kept in private storage. Data is not sold or shared with third parties other than Supabase as the hosting provider.

### Deleting your data

- **Sign out** on the Profile page: the sign-in and avatar are removed from that computer; your local collection stays.
- **Delete your account and all cloud data** on request: open a [GitHub issue](https://github.com/qunnoryda/ZeroDB/issues) titled "Delete account". Do not put your email in the issue — we will contact you to confirm the account is yours. Deleting an account removes the profile, avatar and the entire synced collection from the cloud.

## Online services used by the app

To find covers, lyrics and artist info, and to search and play music online, ZeroDB contacts third-party services: MusicBrainz, Cover Art Archive, Deezer, iTunes, LRCLIB, Genius, NetEase, lyrics.ovh, and sources you connect yourself (Navidrome/Subsonic, Jamendo, Internet Archive, Audius, YouTube and SoundCloud via yt-dlp). Only search queries — track, artist and album titles — are sent to them. Loading info from the internet can be turned off in Settings.

ListenBrainz scrobbling and Discord status work only if you turn them on. Update checks contact GitHub.

## Changes

If this policy changes, the new version will appear on this page with a new date. Questions: [GitHub issues](https://github.com/qunnoryda/ZeroDB/issues).
