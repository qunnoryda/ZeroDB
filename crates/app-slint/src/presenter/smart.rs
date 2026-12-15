//! 2.0: умные плейлисты — раздел на экране «Плейлисты», экран плейлиста (страница 16) и редактор правил
//! (ui/smart.slint). Определения и треки считает ядро (`SmartCommand` / `SmartEvent`); здесь подписи,
//! разбор полей редактора и модели Slint. Играет плейлист через ту же очередь, что и «Треки».

use std::rc::Rc;

use core_model::i18n::{tr, trf, trn};
use core_model::*;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use super::{Presenter, ROW_COVER_PX};
use crate::artwork::Target;
use crate::{AppWindow, SmartActions, SmartRowData, SmartRuleData, TrackRowData, with_presenter};

/// Страница экрана умного плейлиста (app.slint, `page == 16`) и страница «Плейлисты» (10).
const PAGE_SMART: i32 = 16;
const PAGE_PLAYLISTS: i32 = 10;

/// Виды правил в редакторе; индекс совпадает с `SmartRuleData.kind` и разбором в `draft_to_rule`.
fn rule_labels() -> [String; 7] {
    [
        tr("Жанр содержит"),
        tr("Год от–до"),
        tr("Оценка от"),
        tr("Не слушал дней"),
        tr("Слушал раз от"),
        tr("Добавлен за дней"),
        tr("Исполнитель содержит"),
    ]
}

fn rule_label(kind: usize) -> String {
    rule_labels()[kind].clone()
}

/// Название для показа: встроенные плейлисты хранятся по-русски (см. `core::service::smart`),
/// их переводим здесь; пользовательские имена показываются как введены.
fn preset_display_name(name: &str) -> String {
    match name {
        // английские варианты — базы, созданные раньше при английском интерфейсе
        "Любимые (4★ и выше)" | "Favorites (4★ and up)" => tr("Любимые (4★ и выше)"),
        "Часто слушаю" | "Most played" => tr("Часто слушаю"),
        "Давно не слушал" | "Not played recently" => tr("Давно не слушал"),
        "Недавно добавленные" | "Recently added" => tr("Недавно добавленные"),
        other => other.to_string(),
    }
}

/// Порядки в редакторе; совпадают с `SmartSort::ALL`.
fn sort_labels() -> [String; 7] {
    [
        tr("Исполнитель"),
        tr("Название"),
        tr("Недавно добавленные"),
        tr("Часто слушаю"),
        tr("Год"),
        tr("Оценка"),
        tr("Случайно"),
    ]
}

/// Черновик правила: вид и одно-два поля ввода (как в редакторе, до разбора).
#[derive(Clone, Default)]
struct RuleDraft {
    kind: i32,
    value: String,
    value2: String,
}

pub(super) struct SmartState {
    rows_model: Rc<VecModel<SmartRowData>>,
    detail_model: Rc<VecModel<TrackRowData>>,
    rules_model: Rc<VecModel<SmartRuleData>>,
    /// Открытый плейлист (uid). Ответы ядра для других плейлистов игнорируются.
    open_uid: Option<String>,
    /// Определение и треки открытого плейлиста на момент последнего `Detail`.
    detail: Option<SmartPlaylist>,
    detail_tracks: Vec<LibraryTrackRow>,
    /// Редактор: uid редактируемого плейлиста (пусто — новый) и черновик правил.
    editing_uid: String,
    draft: Vec<RuleDraft>,
}

impl SmartState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self {
            rows_model: Rc::new(VecModel::default()),
            detail_model: Rc::new(VecModel::default()),
            rules_model: Rc::new(VecModel::default()),
            open_uid: None,
            detail: None,
            detail_tracks: Vec::new(),
            editing_uid: String::new(),
            draft: Vec::new(),
        };
        let actions = ui.global::<SmartActions>();
        actions.set_rows(ModelRc::from(s.rows_model.clone()));
        actions.set_detail_tracks(ModelRc::from(s.detail_model.clone()));
        actions.set_ed_rules(ModelRc::from(s.rules_model.clone()));
        actions.set_rule_kinds(strings_model(&rule_labels()));
        actions.set_sort_labels(strings_model(&sort_labels()));
        wire(ui);
        s
    }
}

fn strings_model<S: AsRef<str>>(items: &[S]) -> ModelRc<SharedString> {
    ModelRc::new(VecModel::from(items.iter().map(|s| SharedString::from(s.as_ref())).collect::<Vec<_>>()))
}

/// Обработчики из Slint: каждый уходит в презентер.
fn wire(ui: &AppWindow) {
    let a = ui.global::<SmartActions>();
    a.on_open(|uid| with_presenter(move |p| p.smart_open(uid.to_string())));
    a.on_create(|| with_presenter(|p| p.smart_create()));
    a.on_edit(|uid| with_presenter(move |p| p.smart_edit(uid.to_string())));
    a.on_delete(|uid| with_presenter(move |p| p.smart_delete(uid.to_string())));
    a.on_back(|| with_presenter(|p| p.smart_back()));
    a.on_play_track(|i| with_presenter(move |p| p.smart_play_from(i, false)));
    a.on_play_all(|shuffle| with_presenter(move |p| p.smart_play_from(-1, shuffle)));
    a.on_toggle_favorite(|id| with_presenter(move |p| p.smart_toggle_favorite(i64::from(id))));
    a.on_request_cover(|i| with_presenter(move |p| p.request_smart_cover(i)));
    a.on_ed_add_rule(|| with_presenter(|p| p.smart_rule_add()));
    a.on_ed_remove_rule(|i| with_presenter(move |p| p.smart_rule_remove(i)));
    a.on_ed_set_kind(|i, kind| with_presenter(move |p| p.smart_rule_kind(i, kind)));
    a.on_ed_set_value(|i, field, text| with_presenter(move |p| p.smart_rule_value(i, field, text.to_string())));
    a.on_ed_save(|| with_presenter(|p| p.smart_save()));
    a.on_ed_cancel(|| with_presenter(|p| p.smart_cancel()));
}

impl Presenter {
    /// Ответы ядра: список, открытый плейлист, сохранение и удаление.
    pub(super) fn on_smart_event(&mut self, ui: &AppWindow, e: SmartEvent) {
        match e {
            SmartEvent::List { rows } => {
                let data: Vec<SmartRowData> = rows
                    .iter()
                    .map(|r| SmartRowData {
                        uid: r.playlist.uid.clone().into(),
                        name: preset_display_name(&r.playlist.name).into(),
                        meta: rules_summary(&r.playlist).into(),
                        count: i32::try_from(r.track_count).unwrap_or(i32::MAX),
                    })
                    .collect();
                self.smart.rows_model.set_vec(data);
            }
            SmartEvent::Detail { playlist, tracks } => {
                if self.smart.open_uid.as_deref() != Some(playlist.uid.as_str()) {
                    return;
                }
                self.artwork.forget_targets(|t| matches!(t, Target::SmartTrack(_)));
                let rows: Vec<TrackRowData> = tracks.iter().map(|t| self.track_row(t)).collect();
                self.smart.detail_model.set_vec(rows);
                let actions = ui.global::<SmartActions>();
                actions.set_detail_uid(playlist.uid.clone().into());
                actions.set_detail_name(preset_display_name(&playlist.name).into());
                actions.set_detail_meta(rules_summary(&playlist).into());
                actions.set_detail_count(i32::try_from(tracks.len()).unwrap_or(i32::MAX));
                self.smart.detail_tracks = tracks;
                self.smart.detail = Some(playlist);
            }
            SmartEvent::Saved { uid } => {
                ui.global::<SmartActions>().set_editor_open(false);
                // Открытый плейлист изменили: пересчитываем его треки.
                if self.smart.open_uid.as_deref() == Some(uid.as_str()) {
                    self.core.send(UiCommand::Smart(SmartCommand::Open { uid }));
                }
            }
            SmartEvent::Deleted { uid } => {
                if self.smart.open_uid.as_deref() == Some(uid.as_str()) {
                    self.smart.open_uid = None;
                    self.smart.detail = None;
                    self.smart.detail_tracks.clear();
                    ui.set_page(PAGE_PLAYLISTS);
                }
            }
        }
    }

    /// Строка умного плейлиста стала видна: подгрузить обложку (как у строк обычного плейлиста).
    pub fn request_smart_cover(&mut self, index: i32) {
        let Ok(index) = usize::try_from(index) else { return };
        if self.smart.detail_model.row_data(index).is_some_and(|d| d.has_cover) {
            return;
        }
        if let Some(key) = self.smart.detail_tracks.get(index).and_then(|t| t.cover_key.clone())
            && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::SmartTrack(index))
        {
            self.set_target_image(Target::SmartTrack(index), Some(img));
        }
    }

    /// Ключ обложки строки (вызывается из `target_key`).
    pub(super) fn smart_target_key(&self, i: usize) -> Option<CoverKey> {
        self.smart.detail_tracks.get(i)?.cover_key.clone()
    }

    /// Картинка строки (вызывается из `set_target_image`).
    pub(super) fn set_smart_image(&mut self, i: usize, img: Image, has: bool) {
        if let Some(mut d) = self.smart.detail_model.row_data(i) {
            d.cover = img;
            d.has_cover = has;
            self.smart.detail_model.set_row_data(i, d);
        }
    }

    /// Открыть плейлист: сразу страница, треки придут `Detail` (пересчитываются заново).
    pub fn smart_open(&mut self, uid: String) {
        let Some(ui) = self.ui() else { return };
        self.smart.open_uid = Some(uid.clone());
        self.smart.detail = None;
        self.smart.detail_tracks.clear();
        self.smart.detail_model.set_vec(Vec::new());
        let actions = ui.global::<SmartActions>();
        actions.set_detail_uid(uid.clone().into());
        actions.set_detail_name(SharedString::default());
        actions.set_detail_meta(SharedString::default());
        actions.set_detail_count(0);
        ui.set_page(PAGE_SMART);
        self.core.send(UiCommand::Smart(SmartCommand::Open { uid }));
    }

    pub fn smart_back(&mut self) {
        self.smart.open_uid = None;
        self.smart.detail = None;
        if let Some(ui) = self.ui() {
            ui.set_page(PAGE_PLAYLISTS);
        }
        // Счётчики в разделе могли устареть: запросить список заново.
        self.core.send(UiCommand::Smart(SmartCommand::List));
    }

    pub fn smart_create(&mut self) {
        self.smart_open_editor(String::new(), None);
    }

    pub fn smart_edit(&mut self, uid: String) {
        let Some(pl) = self.smart.detail.clone().filter(|p| p.uid == uid) else { return };
        self.smart_open_editor(uid, Some(&pl));
    }

    pub fn smart_delete(&mut self, uid: String) {
        self.core.send(UiCommand::Smart(SmartCommand::Delete { uid }));
    }

    /// Играть плейлист с `start` (отрицательный — с первого; `shuffle` — перемешать, старт случайный).
    /// Очередь собирается так же, как для экрана «Треки» (`play_from`).
    pub fn smart_play_from(&mut self, start: i32, shuffle: bool) {
        let ids: Vec<RecordingId> = self.smart.detail_tracks.iter().map(|t| t.recording_id).collect();
        if ids.is_empty() {
            return;
        }
        let start = match usize::try_from(start) {
            Ok(i) => i,
            Err(_) if shuffle => super::pseudo_random(ids.len()),
            Err(_) => 0,
        };
        self.play_from(ids, start, shuffle);
    }

    pub fn smart_toggle_favorite(&mut self, recording_id: i64) {
        let Some(i) = self.smart.detail_tracks.iter().position(|t| t.recording_id.0 == recording_id) else {
            return;
        };
        let favorite = !self.smart.detail_tracks[i].is_favorite;
        self.smart.detail_tracks[i].is_favorite = favorite;
        if let Some(mut row) = self.smart.detail_model.row_data(i) {
            row.favorite = favorite;
            self.smart.detail_model.set_row_data(i, row);
        }
        self.core.send(UiCommand::Library(LibraryCommand::SetFavorite {
            recording_id: RecordingId(recording_id),
            favorite,
        }));
    }

    // ------------------------------------------------------------------ редактор

    fn smart_open_editor(&mut self, uid: String, pl: Option<&SmartPlaylist>) {
        let Some(ui) = self.ui() else { return };
        let a = ui.global::<SmartActions>();
        a.set_ed_title(if pl.is_some() { tr("Изменить умный плейлист") } else { tr("Новый умный плейлист") }.into());
        a.set_ed_name(pl.map_or_else(String::new, |p| p.name.clone()).into());
        a.set_ed_match_all(pl.is_none_or(|p| p.match_all));
        a.set_ed_sort(pl.map_or(0, |p| i32::try_from(p.sort.index()).unwrap_or(0)));
        a.set_ed_limit(pl.and_then(|p| p.limit).map_or_else(String::new, |n| n.to_string()).into());
        a.set_ed_error(SharedString::default());
        self.smart.draft = pl.map_or_else(Vec::new, |p| p.rules.iter().map(rule_to_draft).collect());
        self.smart.editing_uid = uid;
        self.smart_rules_rebuild();
        a.set_editor_open(true);
    }

    /// Модель правил из черновика (после добавления, удаления и смены вида).
    fn smart_rules_rebuild(&self) {
        let rows: Vec<SmartRuleData> = self
            .smart
            .draft
            .iter()
            .map(|d| SmartRuleData { kind: d.kind, value: d.value.clone().into(), value2: d.value2.clone().into() })
            .collect();
        self.smart.rules_model.set_vec(rows);
    }

    pub fn smart_rule_add(&mut self) {
        self.smart.draft.push(RuleDraft::default());
        self.smart_rules_rebuild();
    }

    pub fn smart_rule_remove(&mut self, index: i32) {
        if let Ok(i) = usize::try_from(index)
            && i < self.smart.draft.len()
        {
            self.smart.draft.remove(i);
            self.smart_rules_rebuild();
        }
    }

    /// Новый вид правила: значения сбрасываются (поля у видов разные).
    pub fn smart_rule_kind(&mut self, index: i32, kind: i32) {
        if let Ok(i) = usize::try_from(index)
            && let Some(d) = self.smart.draft.get_mut(i)
        {
            *d = RuleDraft { kind, ..RuleDraft::default() };
            self.smart_rules_rebuild();
        }
    }

    /// Ввод в поле правила. Модель не перестраивается: иначе сбивается курсор.
    pub fn smart_rule_value(&mut self, index: i32, field: i32, text: String) {
        if let Ok(i) = usize::try_from(index)
            && let Some(d) = self.smart.draft.get_mut(i)
        {
            if field == 0 {
                d.value = text;
            } else {
                d.value2 = text;
            }
        }
    }

    pub fn smart_save(&mut self) {
        let Some(ui) = self.ui() else { return };
        let a = ui.global::<SmartActions>();
        let name = a.get_ed_name().trim().to_string();
        if name.is_empty() {
            a.set_ed_error(tr("Введите название плейлиста").into());
            return;
        }
        let mut rules = Vec::with_capacity(self.smart.draft.len());
        for d in &self.smart.draft {
            match draft_to_rule(d) {
                Ok(rule) => rules.push(rule),
                Err(message) => {
                    a.set_ed_error(message.into());
                    return;
                }
            }
        }
        let limit_text = a.get_ed_limit().trim().to_string();
        let limit = if limit_text.is_empty() {
            None
        } else {
            match limit_text.parse::<u32>() {
                Ok(n) if n > 0 => Some(n),
                _ => {
                    a.set_ed_error(tr("Ограничение — целое число больше нуля, или оставьте поле пустым").into());
                    return;
                }
            }
        };
        let sort = SmartSort::from_index(usize::try_from(a.get_ed_sort()).unwrap_or(0));
        let playlist = SmartPlaylist {
            uid: self.smart.editing_uid.clone(),
            name,
            rules,
            match_all: a.get_ed_match_all(),
            sort,
            limit,
        };
        a.set_ed_error(SharedString::default());
        self.core.send(UiCommand::Smart(SmartCommand::Save { playlist }));
    }

    pub fn smart_cancel(&mut self) {
        if let Some(ui) = self.ui() {
            ui.global::<SmartActions>().set_editor_open(false);
        }
    }
}

fn rule_to_draft(rule: &SmartRule) -> RuleDraft {
    let num = |n: u32| n.to_string();
    let opt_year = |y: &Option<i32>| y.map_or_else(String::new, |y| y.to_string());
    match rule {
        SmartRule::Genre { contains } => RuleDraft { kind: 0, value: contains.clone(), value2: String::new() },
        SmartRule::YearRange { from, to } => RuleDraft { kind: 1, value: opt_year(from), value2: opt_year(to) },
        SmartRule::MinRating(stars) => RuleDraft { kind: 2, value: stars.to_string(), value2: String::new() },
        SmartRule::NotPlayedForDays(days) => RuleDraft { kind: 3, value: num(*days), value2: String::new() },
        SmartRule::PlayedAtLeast(count) => RuleDraft { kind: 4, value: num(*count), value2: String::new() },
        SmartRule::AddedWithinDays(days) => RuleDraft { kind: 5, value: num(*days), value2: String::new() },
        SmartRule::Artist { contains } => RuleDraft { kind: 6, value: contains.clone(), value2: String::new() },
    }
}

/// Разбор черновика; текст ошибки — для строки под полями.
fn draft_to_rule(d: &RuleDraft) -> Result<SmartRule, String> {
    let text = d.value.trim();
    let number = |what: &str| -> Result<u32, String> {
        text.parse::<u32>().map_err(|_| trf("{}: введите целое число", &[&what]))
    };
    match d.kind {
        0 | 6 => {
            if text.is_empty() {
                return Err(trf("{}: введите часть названия", &[&rule_label(d.kind as usize).to_lowercase()]));
            }
            Ok(if d.kind == 0 {
                SmartRule::Genre { contains: text.to_string() }
            } else {
                SmartRule::Artist { contains: text.to_string() }
            })
        }
        1 => {
            let from = parse_year(&d.value)?;
            let to = parse_year(&d.value2)?;
            match (from, to) {
                (None, None) => Err(tr("Год: укажите начало или конец диапазона")),
                (Some(a), Some(b)) if a > b => Err(tr("Год: начало диапазона больше конца")),
                _ => Ok(SmartRule::YearRange { from, to }),
            }
        }
        2 => {
            let stars = number(&tr("Оценка"))?;
            if (1..=5).contains(&stars) {
                Ok(SmartRule::MinRating(stars as u8))
            } else {
                Err(tr("Оценка: от 1 до 5 звёзд"))
            }
        }
        3 => Ok(SmartRule::NotPlayedForDays(number(&tr("Не слушал дней"))?)),
        4 => Ok(SmartRule::PlayedAtLeast(number(&tr("Слушал раз"))?)),
        5 => Ok(SmartRule::AddedWithinDays(number(&tr("Добавлен за дней"))?)),
        _ => Err(tr("Неизвестное правило")),
    }
}

/// Год или пусто (None). Не число — ошибка.
fn parse_year(s: &str) -> Result<Option<i32>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    s.parse::<i32>().map(Some).map_err(|_| tr("Год — это число, например 2004"))
}

/// Короткое описание правил для плитки и заголовка. Пустые правила — «все треки».
fn rules_summary(pl: &SmartPlaylist) -> String {
    let parts: Vec<String> = pl.rules.iter().filter_map(rule_text).collect();
    let mut text = if parts.is_empty() {
        tr("все треки фонотеки")
    } else {
        parts.join(if pl.match_all { " · " } else { " или " })
    };
    if let Some(n) = pl.limit {
        text.push_str(&trf(" · до {}", &[&n]));
    }
    // Первая буква заглавная, остальное строчное: «Жанр содержит «rock» · с 2000 года».
    let mut chars = text.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => text,
    }
}

fn rule_text(rule: &SmartRule) -> Option<String> {
    Some(match rule {
        SmartRule::Genre { contains } if !contains.trim().is_empty() => trf("жанр содержит «{}»", &[&contains.trim()]),
        SmartRule::Artist { contains } if !contains.trim().is_empty() => {
            trf("исполнитель содержит «{}»", &[&contains.trim()])
        }
        SmartRule::YearRange { from: Some(a), to: Some(b) } => trf("годы {}–{}", &[&a, &b]),
        SmartRule::YearRange { from: Some(a), to: None } => trf("с {} года", &[&a]),
        SmartRule::YearRange { from: None, to: Some(b) } => trf("до {} года", &[&b]),
        SmartRule::YearRange { from: None, to: None } => return None,
        SmartRule::MinRating(stars) => trf("оценка от {}★", &[&stars]),
        SmartRule::NotPlayedForDays(days) => trn(i64::from(*days), "не слушал {n} день", "не слушал {n} дня", "не слушал {n} дней"),
        SmartRule::PlayedAtLeast(count) => trn(i64::from(*count), "слушал {n} раз", "слушал {n} раза", "слушал {n} раз"),
        SmartRule::AddedWithinDays(days) => {
            trn(i64::from(*days), "добавлен за {n} день", "добавлен за {n} дня", "добавлен за {n} дней")
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playlist(rules: Vec<SmartRule>, match_all: bool, limit: Option<u32>) -> SmartPlaylist {
        SmartPlaylist { uid: "u".into(), name: "n".into(), rules, match_all, sort: SmartSort::Artist, limit }
    }

    #[test]
    fn summary_reads_like_the_spec_example() {
        let pl = playlist(
            vec![SmartRule::Genre { contains: "rock".into() }, SmartRule::YearRange { from: Some(2000), to: None }],
            true,
            None,
        );
        assert_eq!(rules_summary(&pl), "Жанр содержит «rock» · с 2000 года");
        assert_eq!(rules_summary(&playlist(vec![], true, None)), "Все треки фонотеки");
        assert_eq!(rules_summary(&playlist(vec![SmartRule::MinRating(3)], false, Some(20))), "Оценка от 3★ · до 20");
    }

    #[test]
    fn russian_day_forms() {
        assert_eq!(trn(1, "{n} день", "{n} дня", "{n} дней"), "1 день");
        assert_eq!(trn(3, "{n} день", "{n} дня", "{n} дней"), "3 дня");
        assert_eq!(trn(11, "{n} день", "{n} дня", "{n} дней"), "11 дней");
        assert_eq!(trn(22, "{n} день", "{n} дня", "{n} дней"), "22 дня");
    }

    #[test]
    fn draft_roundtrip_and_validation() {
        let rule = SmartRule::YearRange { from: Some(1990), to: Some(1999) };
        let back = draft_to_rule(&rule_to_draft(&rule)).unwrap();
        assert_eq!(back, rule);
        assert!(draft_to_rule(&RuleDraft { kind: 0, value: "  ".into(), value2: String::new() }).is_err());
        assert!(draft_to_rule(&RuleDraft { kind: 2, value: "6".into(), value2: String::new() }).is_err());
        assert!(draft_to_rule(&RuleDraft { kind: 1, value: String::new(), value2: String::new() }).is_err());
        assert!(draft_to_rule(&RuleDraft { kind: 1, value: "2010".into(), value2: "2000".into() }).is_err());
        assert!(draft_to_rule(&RuleDraft { kind: 3, value: "много".into(), value2: String::new() }).is_err());
    }
}
