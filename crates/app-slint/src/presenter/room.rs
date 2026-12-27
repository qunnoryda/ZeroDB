//! Комната «Слушать вместе» (ADR 0006): раздел в панели «Устройства», плашка над плеером, вход по ссылке и из Discord.

use std::rc::Rc;

use core_model::{RoomCommand, RoomStatus, UiCommand, room_link, show_room_code};
use slint::{ComponentHandle, ModelRc, VecModel};

use super::Presenter;
use crate::{AppWindow, RoomMemberData, Rooms};

impl Presenter {
    pub(super) fn set_room(&mut self, ui: &AppWindow, s: RoomStatus) {
        let rooms = ui.global::<Rooms>();
        if self.room.code != s.code {
            rooms.set_typed(Default::default());
        }
        let inside = !s.code.is_empty();
        rooms.set_code(show_room_code(&s.code).into());
        rooms.set_link(if inside { room_link(&s.code).into() } else { Default::default() });
        rooms.set_online(s.online);
        rooms.set_hosting(s.hosting);
        rooms.set_everyone(s.everyone);
        let members: Vec<_> =
            s.members.iter().map(|m| RoomMemberData { name: m.name.as_str().into(), host: m.host, this: m.this }).collect();
        rooms.set_members(ModelRc::from(Rc::new(VecModel::from(members))));
        self.room = s;
    }

    /// Войти по ссылке `zerodb://room/…` или коду.
    pub fn join_room(&self, code: String) {
        self.core.send(UiCommand::Room(RoomCommand::Join { code }));
    }
}

/// Ссылка-приглашение среди аргументов запуска.
pub fn is_room_link(arg: &str) -> bool {
    arg.get(..9).is_some_and(|p| p.eq_ignore_ascii_case("zerodb://"))
}
