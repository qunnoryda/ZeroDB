//! Скробблинг в ListenBrainz без токена: состояние и команды, сети не нужно.

mod common;

use common::*;
use core_model::*;

#[test]
fn scrobble_without_token_stays_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let h = start(&tmp.path().join("library.db"), &tmp.path().join("covers"), Options::default());

    // После старта ядро присылает состояние: токена нет, очередь пуста.
    let first = wait_for(&h.rx, |e| matches!(e, CoreEvent::Scrobble(_)));
    let CoreEvent::Scrobble(s) = first else { panic!("ожидали состояние скробблинга") };
    assert_eq!(s.user, None);
    assert!(!s.busy);
    assert_eq!(s.pending, 0);

    // Пустой токен отклоняется сразу, без запроса в сеть.
    h.core.send(UiCommand::Scrobble(ScrobbleCommand::SetToken { token: "   ".into() }));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Scrobble(s) if s.message == "Вставьте токен ListenBrainz" && !s.busy));

    h.core.send(UiCommand::Scrobble(ScrobbleCommand::Disconnect));
    wait_for(&h.rx, |e| matches!(e, CoreEvent::Scrobble(s) if s.message == "ListenBrainz отключён" && s.user.is_none()));

    h.core.send(UiCommand::Shutdown);
    h.join.join().unwrap();
}
