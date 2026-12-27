-- ZeroDB: устройства аккаунта и закрытый канал Realtime (ADR 0004).
-- Применить один раз: Supabase → SQL Editor → вставить файл целиком → Run.
-- Повторный запуск безопасен.
--
-- Realtime → Settings: «Allow public access» лучше выключить (все каналы ZeroDB закрытые).

-- Устройства, на которых входили в аккаунт. Кто в сети сейчас — знает канал (Presence), не таблица.
create table if not exists public.devices (
    user_id     uuid        not null default auth.uid() references auth.users (id) on delete cascade,
    id          text        not null check (char_length(id) between 1 and 64),
    name        text        not null check (char_length(name) between 1 and 64),
    platform    text        not null check (char_length(platform) between 1 and 16),
    last_seen   timestamptz not null default now(),
    primary key (user_id, id)
);

alter table public.devices enable row level security;

drop policy if exists "own devices: select" on public.devices;
create policy "own devices: select" on public.devices
    for select to authenticated using (user_id = (select auth.uid()));

drop policy if exists "own devices: insert" on public.devices;
create policy "own devices: insert" on public.devices
    for insert to authenticated with check (user_id = (select auth.uid()));

drop policy if exists "own devices: update" on public.devices;
create policy "own devices: update" on public.devices
    for update to authenticated using (user_id = (select auth.uid())) with check (user_id = (select auth.uid()));

drop policy if exists "own devices: delete" on public.devices;
create policy "own devices: delete" on public.devices
    for delete to authenticated using (user_id = (select auth.uid()));

revoke all on public.devices from anon, public;
grant select, insert, update, delete on public.devices to authenticated;

-- «Был в сети» ставит сервер: часы устройства могут врать.
create or replace function public.devices_touch() returns trigger
    language plpgsql set search_path = '' as $$
begin
    new.last_seen := now();
    return new;
end;
$$;

drop trigger if exists devices_touch on public.devices;
create trigger devices_touch before insert or update on public.devices
    for each row execute function public.devices_touch();

-- Канал `devices:<user_id>`: читать и писать в него может только сам пользователь.
-- RLS на realtime.messages Supabase уже включил; включать её здесь нельзя (таблица не наша).
drop policy if exists "own devices channel: receive" on realtime.messages;
create policy "own devices channel: receive" on realtime.messages
    for select to authenticated
    using (
        extension in ('broadcast', 'presence')
        and (select realtime.topic()) = 'devices:' || (select auth.uid())::text
    );

drop policy if exists "own devices channel: send" on realtime.messages;
create policy "own devices channel: send" on realtime.messages
    for insert to authenticated
    with check (
        extension in ('broadcast', 'presence')
        and (select realtime.topic()) = 'devices:' || (select auth.uid())::text
    );

notify pgrst, 'reload schema';
