-- ZeroDB: отправки одного пользователя идут по очереди (ADR 0003, «Сразу после изменения»).
-- Применить один раз: Supabase → SQL Editor → вставить файл целиком → Run.
-- Повторный запуск безопасен.
--
-- Номер server_seq выдаётся до сохранения строки. Если два устройства отправляют одновременно, меньший номер
-- мог сохраниться позже большего; устройство, забравшее больший, меньший уже не запросит и потеряет строку.
-- Блокировка на пользователя: следующая отправка начинается только после сохранения предыдущей.

create or replace function public.push_rows(rows jsonb)
returns integer
language sql
volatile
security invoker
set search_path = ''
as $$
    select pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended('zerodb-sync:' || (select auth.uid())::text, 0));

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

notify pgrst, 'reload schema';
