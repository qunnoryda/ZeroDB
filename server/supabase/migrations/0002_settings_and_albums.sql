-- ZeroDB: третья партия синхронизации — настройки и сохранённые альбомы.
-- Применить один раз после 0001_sync.sql: Supabase → SQL Editor → вставить файл целиком → Run.
-- Повторный запуск безопасен.
--
-- Новые виды строк в sync_rows:
--   setting        — настройка (uid = ключ, например ui.theme; data = {"value": "..."});
--   saved_release  — сохранённый альбом каталога (uid = deezer:<id>; data — название, исполнитель, обложка).

alter table public.sync_rows drop constraint if exists sync_rows_kind_check;
alter table public.sync_rows add constraint sync_rows_kind_check
    check (kind in ('recording', 'playlist', 'playlist_item', 'favorite', 'history', 'setting', 'saved_release'));

notify pgrst, 'reload schema';
