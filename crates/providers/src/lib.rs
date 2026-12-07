//! Провайдеры данных: локальная папка с тегами (`local`) и дисковый кеш обложек (`covers`).
//! Крейт не знает про UI и SQLite: сканер отдаёт `core_model::ScannedTrack`, хранилище пишет в каталог.
#![forbid(unsafe_code)]

pub mod covers;
pub mod local;
