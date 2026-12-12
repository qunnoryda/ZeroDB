-- ZeroDB: профиль аккаунта (имя, аватарка) и вход через Google/GitHub.
-- Применить один раз: Supabase → SQL Editor → вставить файл целиком → Run.
-- Повторный запуск безопасен (всё через IF NOT EXISTS / ON CONFLICT / DROP POLICY IF EXISTS).
--
-- Вход через Google и GitHub включается отдельно, в панели проекта (не SQL):
--   1. Authentication → Sign In / Providers → Google и GitHub: включить и вписать Client ID и Secret
--      (Google — из Google Cloud Console, GitHub — из OAuth App на github.com).
--      Callback URL провайдера (его указывают в Google Cloud Console и в GitHub OAuth App):
--      https://ycqrkheponoxuyypmxau.supabase.co/auth/v1/callback
--   2. Authentication → URL Configuration → Redirect URLs: добавить http://127.0.0.1:*/callback
--      (локальный приёмник программы; порт меняется в диапазоне 47821–47830).

-- Профиль: одна строка на пользователя. Имя и путь к аватарке; сама картинка — в бакете avatars.
create table if not exists public.profiles (
    user_id      uuid        primary key default auth.uid() references auth.users (id) on delete cascade,
    display_name text        check (char_length(display_name) <= 64),
    avatar_path  text        check (char_length(avatar_path) <= 200),
    updated_at   timestamptz not null default now()
);

-- Каждый видит и меняет только свою строку.
alter table public.profiles enable row level security;

drop policy if exists "own profile: select" on public.profiles;
create policy "own profile: select" on public.profiles
    for select to authenticated using (user_id = (select auth.uid()));

drop policy if exists "own profile: insert" on public.profiles;
create policy "own profile: insert" on public.profiles
    for insert to authenticated with check (user_id = (select auth.uid()));

drop policy if exists "own profile: update" on public.profiles;
create policy "own profile: update" on public.profiles
    for update to authenticated using (user_id = (select auth.uid())) with check (user_id = (select auth.uid()));

-- Доступ только вошедшим пользователям (автоматическая выдача прав в проекте выключена).
revoke all on public.profiles from anon, public;
grant select, insert, update on public.profiles to authenticated;

-- Бакет аватарок: приватный, до 1 МБ, только PNG и JPEG.
insert into storage.buckets (id, name, public, file_size_limit, allowed_mime_types)
values ('avatars', 'avatars', false, 1048576, array['image/png', 'image/jpeg'])
on conflict (id) do update
    set public = false,
        file_size_limit = excluded.file_size_limit,
        allowed_mime_types = excluded.allowed_mime_types;

-- Файлы в бакете: только в своей папке — первый сегмент пути равен user_id.
drop policy if exists "avatars: select own" on storage.objects;
create policy "avatars: select own" on storage.objects
    for select to authenticated
    using (bucket_id = 'avatars' and (storage.foldername(name))[1] = (select auth.uid())::text);

drop policy if exists "avatars: insert own" on storage.objects;
create policy "avatars: insert own" on storage.objects
    for insert to authenticated
    with check (bucket_id = 'avatars' and (storage.foldername(name))[1] = (select auth.uid())::text);

drop policy if exists "avatars: update own" on storage.objects;
create policy "avatars: update own" on storage.objects
    for update to authenticated
    using (bucket_id = 'avatars' and (storage.foldername(name))[1] = (select auth.uid())::text)
    with check (bucket_id = 'avatars' and (storage.foldername(name))[1] = (select auth.uid())::text);

drop policy if exists "avatars: delete own" on storage.objects;
create policy "avatars: delete own" on storage.objects
    for delete to authenticated
    using (bucket_id = 'avatars' and (storage.foldername(name))[1] = (select auth.uid())::text);

-- Перечитать схему Data API, чтобы таблица появилась сразу.
notify pgrst, 'reload schema';
