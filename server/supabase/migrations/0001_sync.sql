-- ZeroDB: синхронизация коллекции (вторая партия аккаунтов).
-- Применить один раз: Supabase → SQL Editor → вставить файл целиком → Run.
-- Повторный запуск безопасен (всё через IF NOT EXISTS / OR REPLACE).
--
-- Одна таблица на все виды данных. Строка — плейлист, строка плейлиста, избранное, прослушивание
-- или запись (метаданные трека). Файлы и пути сюда не попадают никогда.
--   kind        — вид строки;
--   uid         — устойчивый идентификатор с устройства (ADR 0002);
--   data        — поля строки (JSON, у каждого вида свои);
--   deleted     — метка удаления;
--   updated_at  — время изменения на устройстве, мс Unix: побеждает более новое;
--   server_seq  — номер изменения на сервере: устройство забирает всё, что новее своего номера.

create sequence if not exists public.sync_seq;

create table if not exists public.sync_rows (
    user_id     uuid    not null default auth.uid() references auth.users (id) on delete cascade,
    kind        text    not null check (kind in ('recording', 'playlist', 'playlist_item', 'favorite', 'history')),
    uid         text    not null check (char_length(uid) between 1 and 64),
    data        jsonb   not null default '{}'::jsonb check (pg_column_size(data) <= 16384),
    deleted     boolean not null default false,
    updated_at  bigint  not null,
    server_seq  bigint  not null default nextval('public.sync_seq'),
    primary key (user_id, kind, uid)
);

create index if not exists sync_rows_user_seq on public.sync_rows (user_id, server_seq);

-- Каждый видит и меняет только свои строки.
alter table public.sync_rows enable row level security;

drop policy if exists "own rows: select" on public.sync_rows;
create policy "own rows: select" on public.sync_rows
    for select to authenticated using (user_id = (select auth.uid()));

drop policy if exists "own rows: insert" on public.sync_rows;
create policy "own rows: insert" on public.sync_rows
    for insert to authenticated with check (user_id = (select auth.uid()));

drop policy if exists "own rows: update" on public.sync_rows;
create policy "own rows: update" on public.sync_rows
    for update to authenticated using (user_id = (select auth.uid())) with check (user_id = (select auth.uid()));

-- Доступ только вошедшим пользователям (автоматическая выдача прав в проекте выключена).
revoke all on public.sync_rows from anon, public;
grant select, insert, update on public.sync_rows to authenticated;
revoke all on sequence public.sync_seq from anon, public;
grant usage, select on sequence public.sync_seq to authenticated;

-- Отправка пачки строк. Существующая строка заменяется, только если присланная новее
-- (строго больше updated_at; при равном времени удаление побеждает изменение): повторная отправка
-- того же ничего не меняет и не сдвигает server_seq, поэтому устройства не гоняют одни и те же строки
-- по кругу. Возвращает число изменённых строк.
create or replace function public.push_rows(rows jsonb)
returns integer
language sql
security invoker
set search_path = ''
as $$
    with changed as (
        insert into public.sync_rows as s (user_id, kind, uid, data, deleted, updated_at)
        select (select auth.uid()), r.kind, r.uid, coalesce(r.data, '{}'::jsonb), coalesce(r.deleted, false), r.updated_at
        from jsonb_to_recordset(rows) as r(kind text, uid text, data jsonb, deleted boolean, updated_at bigint)
        on conflict (user_id, kind, uid) do update
            set data = excluded.data,
                deleted = excluded.deleted,
                updated_at = excluded.updated_at,
                server_seq = nextval('public.sync_seq')
            where excluded.updated_at > s.updated_at
               or (excluded.updated_at = s.updated_at and excluded.deleted and not s.deleted)
        returning 1
    )
    select count(*)::integer from changed;
$$;

revoke all on function public.push_rows(jsonb) from anon, public;
grant execute on function public.push_rows(jsonb) to authenticated;

-- Перечитать схему Data API, чтобы таблица и функция появились сразу.
notify pgrst, 'reload schema';
