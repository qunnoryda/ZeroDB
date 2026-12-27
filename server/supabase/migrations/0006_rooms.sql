-- ZeroDB: комнаты «Слушать вместе» — закрытые каналы Realtime по коду (ADR 0006).
-- Применить один раз: Supabase → SQL Editor → вставить файл целиком → Run.
-- Повторный запуск безопасен. Таблиц нет: комната живёт, пока в ней есть люди.

-- Канал `room:<код>`: войти может любой, кто вошёл в аккаунт ZeroDB и знает код.
-- Код — 8 знаков из 31 (~8,5·10^11 вариантов): перебором не найти.
drop policy if exists "rooms: receive" on realtime.messages;
create policy "rooms: receive" on realtime.messages
    for select to authenticated
    using (
        extension in ('broadcast', 'presence')
        and (select realtime.topic()) ~ '^room:[A-HJKMNP-Z2-9]{8}$'
    );

drop policy if exists "rooms: send" on realtime.messages;
create policy "rooms: send" on realtime.messages
    for insert to authenticated
    with check (
        extension in ('broadcast', 'presence')
        and (select realtime.topic()) ~ '^room:[A-HJKMNP-Z2-9]{8}$'
    );
