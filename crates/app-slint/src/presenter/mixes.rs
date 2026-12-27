//! Миксы: раздел «Миксы для вас» на «Главной» и страница микса (17), ui/mix.slint.
//!
//! Состав миксов собирает ядро (`HomeEvent::Mixes`, `MixOpened`); здесь — названия и подписи, знак микса
//! (четыре столбика-окна в обложки), обложки и модели. Второй `Mixes` (с треками из сети) обновляет карточки
//! на месте по `id`: картинки и прокрутка ряда сохраняются.

use std::rc::Rc;
use std::time::Duration;

use chrono::{Datelike, Local};
use core_model::i18n::{tr, trf};
use core_model::*;
use slint::{ComponentHandle, Image, Model, ModelRc, Timer, TimerMode, VecModel};

use super::home::month_short_genitive;
use super::stats::fmt_listened;
use super::{Presenter, ROW_COVER_PX, TILE_COVER_PX, artist_label, format_duration, tracks_word};
use crate::artwork::Target;
use crate::{AppWindow, MixActions, MixCardData, MixSliceData, TrackRowData, with_presenter};

/// Страницы app.slint: микс и «Главная».
const PAGE_MIX: i32 = 17;
const PAGE_HOME: i32 = 13;
/// Обложек в знаке микса и столбиков в нём.
const BARS: usize = 4;
/// Миниатюра для карточки: столбики 120 px. При крупном масштабе экрана нужна плитка побольше.
const CARD_COVER_PX: u16 = 128;
/// Сколько ждём треки открытого микса или его сохранение, прежде чем сказать, что не вышло.
const CORE_WAIT: Duration = Duration::from_secs(10);

/// `MixActions.state`.
const STATE_WAIT: i32 = 0;
const STATE_READY: i32 = 1;
const STATE_FAILED: i32 = 2;

/// Высоты столбиков: у каждого микса свой силуэт. Под курсором высоты переходят к соседнему столбику.
const SHAPES: [[f32; BARS]; 6] = [
    [0.72, 1.0, 0.58, 0.86],
    [1.0, 0.64, 0.88, 0.54],
    [0.56, 0.8, 1.0, 0.68],
    [0.86, 0.56, 0.74, 1.0],
    [0.64, 1.0, 0.82, 0.6],
    [0.9, 0.7, 0.54, 1.0],
];

// ===================================================================== подписи

fn capitalized(s: &str) -> String {
    let mut chars = s.trim().chars();
    chars.next().map(|c| c.to_uppercase().collect::<String>() + chars.as_str()).unwrap_or_default()
}

/// Название микса для карточки и страницы.
fn mix_title(kind: &MixKind) -> String {
    match kind {
        MixKind::Daily => tr("Микс дня"),
        MixKind::Artist { name } => trf("Микс: {}", &[&artist_label(name)]),
        MixKind::Track { title, .. } => trf("По песне «{}»", &[title]),
        MixKind::Genre { name } => capitalized(name),
        MixKind::PartOfDay { part } => match part {
            DayPart::Morning => tr("Утренний микс"),
            DayPart::Day => tr("Дневной микс"),
            DayPart::Evening => tr("Вечерний микс"),
            DayPart::Night => tr("Ночной микс"),
        },
        MixKind::Discover => tr("Открытия"),
        MixKind::Rewind => tr("Из прошлого"),
    }
}

/// На чём собран микс — строка на странице (и подпись карточки, если исполнителей нет).
fn mix_basis(kind: &MixKind) -> String {
    match kind {
        MixKind::Daily => tr("Любимое и частое за последние недели, немного нового"),
        MixKind::Artist { name } => trf("{} и похожие исполнители", &[&artist_label(name)]),
        MixKind::Track { artist, .. } if artist.trim().is_empty() => tr("Сначала эта песня, дальше похожее"),
        MixKind::Track { artist, .. } => trf("Сначала эта песня ({}), дальше похожее", &[&artist_label(artist)]),
        MixKind::Genre { .. } => tr("Этот жанр в вашей музыке"),
        MixKind::PartOfDay { part } => match part {
            DayPart::Morning => tr("То, что вы обычно слушаете утром"),
            DayPart::Day => tr("То, что вы обычно слушаете днём"),
            DayPart::Evening => tr("То, что вы обычно слушаете вечером"),
            DayPart::Night => tr("То, что вы обычно слушаете ночью"),
        },
        MixKind::Discover => tr("Новое для вас от исполнителей, похожих на любимых"),
        MixKind::Rewind => tr("Вы часто это слушали, но давно не включали"),
    }
}

/// Подпись карточки: исполнители микса. Имя, которое уже стоит в названии, не повторяется.
fn mix_subtitle(mix: &Mix) -> String {
    let own = match &mix.kind {
        MixKind::Artist { name } => name.trim().to_lowercase(),
        _ => String::new(),
    };
    let names: Vec<String> =
        mix.artists.iter().filter(|a| !a.trim().is_empty() && a.trim().to_lowercase() != own).map(|a| artist_label(a)).collect();
    if names.is_empty() { mix_basis(&mix.kind) } else { names.join(", ") }
}

/// «30 треков · 1 ч 52 мин»; пока треков нет — только их число.
fn mix_meta(count: usize, tracks: &[MixTrack]) -> String {
    let total: u64 = tracks.iter().filter_map(|t| t.duration_ms).sum();
    let count = tracks_word(count);
    if total == 0 { count } else { format!("{count} · {}", fmt_listened(i64::try_from(total).unwrap_or(i64::MAX))) }
}

/// Имя плейлиста: название микса и дата, «Микс дня · 24 дек. 2026».
fn save_name(title: &str, year: i32, month0: usize, day: u32) -> String {
    let date = trf("{} {}", &[&day, &month_short_genitive(month0)]);
    format!("{title} · {date} {year}")
}

// ===================================================================== знак микса

/// Столбик: номер обложки, номер столбика внутри неё и на сколько столбиков она растянута.
/// `parts == 0` — обложек нет.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Slice {
    cover: usize,
    part: usize,
    parts: usize,
}

/// Раскладка обложек по столбикам: одна занимает все четыре, две — по паре, из трёх первая — пару.
fn art_slices(covers: usize) -> [Slice; BARS] {
    let widths: &[usize] = match covers {
        0 => return [Slice { cover: 0, part: 0, parts: 0 }; BARS],
        1 => &[4],
        2 => &[2, 2],
        3 => &[2, 1, 1],
        _ => &[1, 1, 1, 1],
    };
    let mut all = widths.iter().enumerate().flat_map(|(cover, &parts)| (0..parts).map(move |part| Slice { cover, part, parts }));
    std::array::from_fn(|_| all.next().expect("ширины в сумме дают 4"))
}

/// Силуэт микса: зависит от `id`, но не такой же, как у соседа слева.
fn pick_shape(id: &str, prev: Option<usize>) -> usize {
    let hash = id.bytes().fold(5381u32, |h, b| h.wrapping_mul(33) ^ u32::from(b));
    let shape = hash as usize % SHAPES.len();
    if Some(shape) == prev { (shape + 1) % SHAPES.len() } else { shape }
}

/// Столбики знака. `held` — картинки, которые уже есть: по ключу обложки.
fn slice_rows(covers: &[CoverKey], shape: usize, held: impl Fn(&CoverKey) -> Option<Image>) -> Vec<MixSliceData> {
    let levels = SHAPES[shape % SHAPES.len()];
    art_slices(covers.len())
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let img = covers.get(s.cover).and_then(&held);
            MixSliceData {
                has_cover: img.is_some(),
                cover: img.unwrap_or_default(),
                part: s.part as i32,
                parts: s.parts as i32,
                level: levels[i],
                level_hot: levels[(i + 1) % BARS],
            }
        })
        .collect()
}

/// Знак микса: обложки, силуэт и модель столбиков (одна на всё время жизни карточки).
struct Art {
    covers: Vec<CoverKey>,
    shape: usize,
    slices: Rc<VecModel<MixSliceData>>,
}

impl Art {
    fn new(covers: &[CoverKey], shape: usize) -> Self {
        Self { covers: covers.to_vec(), shape, slices: Rc::new(VecModel::from(slice_rows(covers, shape, |_| None))) }
    }

    /// Картинка обложки, если она уже показана.
    fn held(&self, key: &CoverKey) -> Option<Image> {
        let slot = self.covers.iter().position(|k| k == key)?;
        let i = art_slices(self.covers.len()).iter().position(|s| s.cover == slot)?;
        self.slices.row_data(i).filter(|d| d.has_cover).map(|d| d.cover)
    }

    /// Новый набор обложек: те, что уже загружены, остаются на экране.
    fn update(&mut self, covers: &[CoverKey], shape: usize) {
        if self.covers == covers && self.shape == shape {
            return;
        }
        let rows = slice_rows(covers, shape, |k| self.held(k));
        for (i, d) in rows.into_iter().enumerate() {
            if self.slices.row_data(i).as_ref() != Some(&d) {
                self.slices.set_row_data(i, d);
            }
        }
        self.covers = covers.to_vec();
        self.shape = shape;
    }

    fn set_image(&self, slot: usize, img: &Image, has: bool) {
        for (i, s) in art_slices(self.covers.len()).iter().enumerate() {
            if s.parts > 0
                && s.cover == slot
                && let Some(mut d) = self.slices.row_data(i)
            {
                d.cover = img.clone();
                d.has_cover = has;
                self.slices.set_row_data(i, d);
            }
        }
    }

    fn key(&self, slot: usize) -> Option<CoverKey> {
        self.covers.get(slot).cloned()
    }

    /// Обложки для загрузки: номер и ключ, не больше числа столбиков.
    fn wanted(&self) -> Vec<(usize, CoverKey)> {
        self.covers.iter().take(BARS).cloned().enumerate().collect()
    }
}

// ===================================================================== карточки

struct Row {
    mix: Mix,
    art: Art,
    /// Карточку уже показывали: её обложки запрашиваются и после обновления набора.
    asked: bool,
}

/// Карточки «Главной»: строки и модель всегда в одном порядке.
#[derive(Default)]
struct Rows {
    rows: Vec<Row>,
    model: Rc<VecModel<MixCardData>>,
}

fn card(mix: &Mix, art: &Art) -> MixCardData {
    MixCardData {
        id: mix.id.clone().into(),
        title: mix_title(&mix.kind).into(),
        subtitle: mix_subtitle(mix).into(),
        slices: ModelRc::from(art.slices.clone()),
    }
}

impl Rows {
    /// Привести карточки к новому набору: знакомые `id` остаются (переезжают, если сменился порядок),
    /// новые вставляются, лишние убираются.
    fn update(&mut self, items: Vec<Mix>) {
        let len = items.len();
        for (i, mix) in items.into_iter().enumerate() {
            let prev = i.checked_sub(1).map(|p| self.rows[p].art.shape);
            match self.rows[i..].iter().position(|r| r.mix.id == mix.id) {
                Some(ahead) => {
                    if ahead > 0 {
                        let row = self.rows.remove(i + ahead);
                        self.rows.insert(i, row);
                        let data = self.model.remove(i + ahead);
                        self.model.insert(i, data);
                    }
                    let row = &mut self.rows[i];
                    let shape = row.art.shape;
                    row.art.update(&mix.covers, shape);
                    row.mix = mix;
                    self.refresh_card(i);
                }
                None => {
                    let art = Art::new(&mix.covers, pick_shape(&mix.id, prev));
                    self.model.insert(i, card(&mix, &art));
                    self.rows.insert(i, Row { mix, art, asked: false });
                }
            }
        }
        while self.rows.len() > len {
            self.rows.pop();
            self.model.remove(self.rows.len());
        }
    }

    /// Подписи карточки заново (микс обновился или сменился язык).
    fn refresh_card(&self, i: usize) {
        let data = card(&self.rows[i].mix, &self.rows[i].art);
        if self.model.row_data(i).as_ref() != Some(&data) {
            self.model.set_row_data(i, data);
        }
    }
}

/// Открытый микс (страница 17).
struct OpenMix {
    mix: Mix,
    art: Art,
    tracks: Vec<MixTrack>,
}

pub(super) struct MixesState {
    home: Rows,
    open: Option<OpenMix>,
    tracks_model: Rc<VecModel<TrackRowData>>,
    wait: Timer,
    /// Имя плейлиста, который сейчас сохраняет ядро, и `id` его микса.
    saving: Option<(String, String)>,
    save_wait: Timer,
}

impl MixesState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self {
            home: Rows::default(),
            open: None,
            tracks_model: Rc::new(VecModel::default()),
            wait: Timer::default(),
            saving: None,
            save_wait: Timer::default(),
        };
        let a = ui.global::<MixActions>();
        a.set_rows(ModelRc::from(s.home.model.clone()));
        a.set_tracks(ModelRc::from(s.tracks_model.clone()));
        a.on_open(|id| with_presenter(move |p| p.mix_open(id.to_string())));
        a.on_play(|id| with_presenter(move |p| p.mix_play(id.to_string(), None, false)));
        a.on_request_card_covers(|i| with_presenter(move |p| p.request_mix_card(i)));
        a.on_request_page_covers(|| with_presenter(|p| p.request_mix_page()));
        a.on_request_track_cover(|i| with_presenter(move |p| p.request_mix_track_cover(i)));
        a.on_play_track(|i| with_presenter(move |p| p.mix_play_open(usize::try_from(i).ok(), false)));
        a.on_play_all(|shuffle| with_presenter(move |p| p.mix_play_open(None, shuffle)));
        a.on_save(|| with_presenter(|p| p.mix_save()));
        s
    }

    /// Строки страницы микса — для общих обновлений «играет» и «в избранном».
    pub(super) fn track_model(&self) -> &Rc<VecModel<TrackRowData>> {
        &self.tracks_model
    }

    pub(super) fn track_id(&self, i: usize) -> Option<i64> {
        Some(self.open.as_ref()?.tracks.get(i)?.recording_id.0)
    }

    /// Избранное переключили: данные страницы (строки модели правит `toggle_favorite`).
    pub(super) fn set_favorite(&mut self, recording_id: i64, favorite: bool) {
        for t in self.open.iter_mut().flat_map(|o| &mut o.tracks).filter(|t| t.recording_id.0 == recording_id) {
            t.is_favorite = favorite;
        }
    }
}

impl Presenter {
    // ================================================================= события ядра

    /// Набор миксов для «Главной»; пустой — раздел скрыт.
    pub(super) fn apply_mixes(&mut self, items: Vec<Mix>) {
        // Цели привязаны к местам карточек, места могли смениться: снимаем и запрашиваем заново.
        self.artwork.forget_targets(|t| matches!(t, Target::HomeMix(..)));
        self.mixes.home.update(items);
        for i in 0..self.mixes.home.rows.len() {
            if self.mixes.home.rows[i].asked {
                self.load_mix_card(i);
            }
        }
    }

    pub(super) fn apply_mix_opened(&mut self, ui: &AppWindow, mix: Mix, tracks: Vec<MixTrack>) {
        let Some(open) = self.mixes.open.as_mut().filter(|o| o.mix.id == mix.id) else { return };
        self.mixes.wait.stop();
        let same = open.tracks == tracks;
        let shape = open.art.shape;
        open.art.update(&mix.covers, shape);
        open.mix = mix;
        if !same {
            open.tracks = tracks;
            self.artwork.forget_targets(|t| matches!(t, Target::MixTrack(_)));
            let rows: Vec<TrackRowData> = self.mixes.open.iter().flat_map(|o| &o.tracks).map(|t| self.mix_track_row(t)).collect();
            self.mixes.tracks_model.set_vec(rows);
        }
        ui.global::<MixActions>().set_state(STATE_READY);
        self.show_mix_texts(ui);
        self.request_mix_page();
    }

    /// Запись из сети стала записью фонотеки: строка микса держит новый `id`.
    pub(super) fn mix_promoted(&mut self, from: RecordingId, to: RecordingId) {
        let Some(open) = self.mixes.open.as_mut() else { return };
        for (i, t) in open.tracks.iter_mut().enumerate().filter(|(_, t)| t.recording_id == from) {
            t.recording_id = to;
            if let Some(mut d) = self.mixes.tracks_model.row_data(i) {
                d.recording_id = to.0 as i32;
                self.mixes.tracks_model.set_row_data(i, d);
            }
        }
    }

    /// Обложка записи обновилась: строки, которые её показывают.
    pub(super) fn mix_cover_updated(&mut self, recording_id: RecordingId, key: &CoverKey) -> Vec<Target> {
        let Some(open) = self.mixes.open.as_mut() else { return Vec::new() };
        let mut changed = Vec::new();
        for (i, t) in open.tracks.iter_mut().enumerate().filter(|(_, t)| t.recording_id == recording_id) {
            t.cover_key = Some(key.clone());
            changed.push(Target::MixTrack(i));
        }
        changed
    }

    /// Ядро сохранило микс плейлистом (пришёл список плейлистов с ним): сказать об этом.
    pub(super) fn mix_saved_check(&mut self, ui: &AppWindow, names: &[String]) {
        let Some((id, name)) = self.mixes.saving.take_if(|(_, name)| names.iter().any(|n| n.starts_with(name.as_str()))) else {
            return;
        };
        if self.mixes.open.as_ref().is_some_and(|o| o.mix.id == id) {
            ui.global::<MixActions>().set_save_state(2);
        }
        self.show_playlist_notice(ui, trf("Сохранено в плейлисты: «{}»", &[&name]));
    }

    /// Ядро сообщило об ошибке (её текст покажет плашка): если сохранялся микс, кнопка снова доступна; если ждали
    /// треки — больше не ждём (придут позже — страница всё равно их покажет).
    pub(super) fn mix_error(&mut self, ui: &AppWindow) {
        let a = ui.global::<MixActions>();
        if self.mixes.saving.take().is_some() {
            a.set_save_state(0);
        }
        if self.mixes.wait.running() {
            self.mixes.wait.stop();
            a.set_state(STATE_FAILED);
        }
    }

    /// Сменился язык: названия и подписи собираются здесь.
    pub(super) fn relabel_mixes(&mut self, ui: &AppWindow) {
        for i in 0..self.mixes.home.rows.len() {
            self.mixes.home.refresh_card(i);
        }
        self.show_mix_texts(ui);
    }

    // ================================================================= страница микса

    /// Открыть микс: страница с названием и знаком — сразу, треки придут `MixOpened`.
    pub fn mix_open(&mut self, id: String) {
        let Some(ui) = self.ui() else { return };
        let Some(row) = self.mixes.home.rows.iter().find(|r| r.mix.id == id) else { return };
        let a = ui.global::<MixActions>();
        // Тот же микс открыли снова: прежние строки остаются, пока ядро не ответит.
        let again = self.mixes.open.as_ref().is_some_and(|o| o.mix.id == id && !o.tracks.is_empty());
        if !again {
            let open = OpenMix { mix: row.mix.clone(), art: Art::new(&row.mix.covers, row.art.shape), tracks: Vec::new() };
            // Обложки карточки уже в памяти: показываем их, пока грузятся крупные.
            for (slot, key) in open.art.wanted() {
                if let Some(img) = row.art.held(&key) {
                    open.art.set_image(slot, &img, true);
                }
            }
            a.set_slices(ModelRc::from(open.art.slices.clone()));
            self.artwork.forget_targets(|t| matches!(t, Target::MixCover(_) | Target::MixTrack(_)));
            self.mixes.tracks_model.set_vec(Vec::new());
            self.mixes.open = Some(open);
            a.set_state(STATE_WAIT);
            let saving = self.mixes.saving.as_ref().is_some_and(|(mix, _)| *mix == id);
            a.set_save_state(i32::from(saving));
            self.mixes.wait.start(TimerMode::SingleShot, CORE_WAIT, || {
                with_presenter(|p| {
                    if let Some(ui) = p.ui() {
                        ui.global::<MixActions>().set_state(STATE_FAILED);
                    }
                });
            });
        }
        self.show_mix_texts(&ui);
        ui.set_page(PAGE_MIX);
        self.request_mix_page();
        self.core.send(UiCommand::Home(HomeCommand::OpenMix { id }));
    }

    fn show_mix_texts(&self, ui: &AppWindow) {
        let Some(open) = &self.mixes.open else { return };
        let count = if open.tracks.is_empty() { open.mix.track_count as usize } else { open.tracks.len() };
        let a = ui.global::<MixActions>();
        a.set_title(mix_title(&open.mix.kind).into());
        a.set_basis(mix_basis(&open.mix.kind).into());
        a.set_meta(mix_meta(count, &open.tracks).into());
    }

    fn mix_track_row(&self, t: &MixTrack) -> TrackRowData {
        TrackRowData {
            recording_id: t.recording_id.0 as i32,
            title: t.title.clone().into(),
            artist: artist_label(&t.artist).into(),
            album: t.album.clone().into(),
            duration: format_duration(t.duration_ms).into(),
            favorite: t.is_favorite,
            playing: Some(t.recording_id) == self.active_recording,
            source: if t.source.is_empty() { tr("Локально") } else { t.source.clone() }.into(),
            ..Default::default()
        }
    }

    fn mix_play(&self, id: String, start: Option<usize>, shuffle: bool) {
        self.core.send(UiCommand::Home(HomeCommand::PlayMix { id, start, shuffle }));
    }

    fn mix_play_open(&self, start: Option<usize>, shuffle: bool) {
        if let Some(open) = &self.mixes.open {
            self.mix_play(open.mix.id.clone(), start, shuffle);
        }
    }

    /// «Сохранить как плейлист»: имя — название микса и сегодняшняя дата.
    fn mix_save(&mut self) {
        let (Some(ui), Some(open)) = (self.ui(), &self.mixes.open) else { return };
        let today = Local::now().date_naive();
        let id = open.mix.id.clone();
        let name = save_name(&mix_title(&open.mix.kind), today.year(), today.month0() as usize, today.day());
        ui.global::<MixActions>().set_save_state(1);
        self.mixes.saving = Some((id.clone(), name.clone()));
        self.core.send(UiCommand::Home(HomeCommand::SaveMix { id, name }));
        // Ядро молчит, если сохранять нечего: кнопка не должна остаться занятой навсегда.
        self.mixes.save_wait.start(TimerMode::SingleShot, CORE_WAIT, || {
            with_presenter(|p| {
                if let Some(ui) = p.ui().filter(|_| p.mixes.saving.take().is_some()) {
                    ui.global::<MixActions>().set_save_state(0);
                    p.show_playlist_notice(&ui, tr("Микс не сохранился. Попробуйте ещё раз."));
                }
            });
        });
    }

    // ================================================================= обложки

    /// Карточка видна: загрузить её обложки (и после возврата окна — заново).
    fn request_mix_card(&mut self, index: i32) {
        let (Some(ui), Ok(i)) = (self.ui(), usize::try_from(index)) else { return };
        if ui.get_page() != PAGE_HOME {
            self.hidden_cover_asks = true;
            return;
        }
        if let Some(row) = self.mixes.home.rows.get_mut(i) {
            row.asked = true;
            self.load_mix_card(i);
        }
    }

    fn load_mix_card(&mut self, i: usize) {
        let large = self.ui().is_some_and(|ui| ui.window().scale_factor() > 1.25);
        let px = if large { TILE_COVER_PX } else { CARD_COVER_PX };
        for (slot, key) in self.mixes.home.rows[i].art.wanted() {
            let target = Target::HomeMix(i, slot);
            if let Some((img, _)) = self.request(&key, px, target) {
                self.set_mix_image(target, img, true);
            }
        }
    }

    fn request_mix_page(&mut self) {
        for (slot, key) in self.mixes.open.as_ref().map(|o| o.art.wanted()).unwrap_or_default() {
            if let Some((img, _)) = self.request(&key, TILE_COVER_PX, Target::MixCover(slot)) {
                self.set_mix_image(Target::MixCover(slot), img, true);
            }
        }
    }

    pub(super) fn request_mix_track_cover(&mut self, index: i32) {
        let Ok(i) = usize::try_from(index) else { return };
        if self.mixes.tracks_model.row_data(i).is_some_and(|d| d.has_cover) {
            return;
        }
        if let Some(key) = self.mix_target_key(Target::MixTrack(i))
            && let Some((img, _)) = self.request(&key, ROW_COVER_PX, Target::MixTrack(i))
        {
            self.set_mix_image(Target::MixTrack(i), img, true);
        }
    }

    pub(super) fn mix_target_key(&self, t: Target) -> Option<CoverKey> {
        match t {
            Target::HomeMix(i, slot) => self.mixes.home.rows.get(i)?.art.key(slot),
            Target::MixCover(slot) => self.mixes.open.as_ref()?.art.key(slot),
            Target::MixTrack(i) => self.mixes.open.as_ref()?.tracks.get(i)?.cover_key.clone(),
            _ => None,
        }
    }

    pub(super) fn set_mix_image(&mut self, t: Target, img: Image, has: bool) {
        match t {
            Target::HomeMix(i, slot) => {
                if let Some(row) = self.mixes.home.rows.get(i) {
                    row.art.set_image(slot, &img, has);
                }
            }
            Target::MixCover(slot) => {
                if let Some(open) = &self.mixes.open {
                    open.art.set_image(slot, &img, has);
                }
            }
            Target::MixTrack(i) => {
                if let Some(mut d) = self.mixes.tracks_model.row_data(i) {
                    d.cover = img;
                    d.has_cover = has;
                    self.mixes.tracks_model.set_row_data(i, d);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mix(id: &str, kind: MixKind, covers: &[&str], artists: &[&str]) -> Mix {
        Mix {
            id: id.into(),
            kind,
            covers: covers.iter().map(|c| CoverKey((*c).into())).collect(),
            artists: artists.iter().map(|a| (*a).into()).collect(),
            track_count: 30,
        }
    }

    fn picture() -> Image {
        Image::from_rgba8(slint::SharedPixelBuffer::new(2, 2))
    }

    fn ids(rows: &Rows) -> Vec<String> {
        let model: Vec<String> = rows.model.iter().map(|d| d.id.to_string()).collect();
        assert_eq!(model, rows.rows.iter().map(|r| r.mix.id.clone()).collect::<Vec<_>>(), "модель и строки разошлись");
        model
    }

    #[test]
    fn every_kind_has_title_and_basis() {
        let part = |part| MixKind::PartOfDay { part };
        let cases = [
            (MixKind::Daily, "Микс дня"),
            (MixKind::Artist { name: "Кино".into() }, "Микс: Кино"),
            (MixKind::Track { title: "Creep".into(), artist: "Radiohead".into() }, "По песне «Creep»"),
            (MixKind::Genre { name: "synth-pop".into() }, "Synth-pop"),
            (part(DayPart::Morning), "Утренний микс"),
            (part(DayPart::Day), "Дневной микс"),
            (part(DayPart::Evening), "Вечерний микс"),
            (part(DayPart::Night), "Ночной микс"),
            (MixKind::Discover, "Открытия"),
            (MixKind::Rewind, "Из прошлого"),
        ];
        for (kind, title) in cases {
            assert_eq!(mix_title(&kind), title);
            assert!(!mix_basis(&kind).is_empty(), "{title}: нет строки «на чём собран»");
        }
        let track = MixKind::Track { title: "Creep".into(), artist: "Radiohead".into() };
        assert_eq!(mix_basis(&track), "Сначала эта песня (Radiohead), дальше похожее");
    }

    #[test]
    fn subtitle_lists_artists_without_repeating_the_title() {
        assert_eq!(mix_subtitle(&mix("a", MixKind::Daily, &[], &["Blur", "Muse"])), "Blur, Muse");
        let own = MixKind::Artist { name: "Muse".into() };
        assert_eq!(mix_subtitle(&mix("a", own.clone(), &[], &["muse", "Blur"])), "Blur");
        assert_eq!(mix_subtitle(&mix("a", own, &[], &["Muse"])), "Muse и похожие исполнители");
        assert_eq!(mix_subtitle(&mix("a", MixKind::Rewind, &[], &[])), mix_basis(&MixKind::Rewind));
    }

    #[test]
    fn meta_and_playlist_name() {
        let track = |duration_ms| MixTrack {
            recording_id: RecordingId(1),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            duration_ms,
            cover_key: None,
            is_favorite: false,
            source: String::new(),
        };
        assert_eq!(mix_meta(2, &[track(Some(3_600_000)), track(Some(720_000))]), "2 трека · 1 ч 12 мин");
        assert_eq!(mix_meta(30, &[]), "30 треков");
        assert_eq!(mix_meta(1, &[track(None)]), "1 трек");
        assert_eq!(save_name("Микс дня", 2026, 11, 24), "Микс дня · 24 дек. 2026");
    }

    #[test]
    fn art_fills_four_bars_for_any_number_of_covers() {
        let layout = |n| art_slices(n).map(|s| (s.cover, s.part, s.parts));
        assert_eq!(layout(0), [(0, 0, 0); 4]);
        assert_eq!(layout(1), [(0, 0, 4), (0, 1, 4), (0, 2, 4), (0, 3, 4)]);
        assert_eq!(layout(2), [(0, 0, 2), (0, 1, 2), (1, 0, 2), (1, 1, 2)]);
        assert_eq!(layout(3), [(0, 0, 2), (0, 1, 2), (1, 0, 1), (2, 0, 1)]);
        assert_eq!(layout(4), [(0, 0, 1), (1, 0, 1), (2, 0, 1), (3, 0, 1)]);
        assert_eq!(layout(7), layout(4));
    }

    #[test]
    fn image_reaches_every_bar_of_its_cover() {
        let covers = [CoverKey("a".into()), CoverKey("b".into()), CoverKey("c".into())];
        let art = Art::new(&covers, 0);
        art.set_image(0, &picture(), true);
        assert_eq!(art.slices.iter().map(|d| d.has_cover).collect::<Vec<_>>(), [true, true, false, false]);
        // без обложек картинке встать некуда
        let empty = Art::new(&[], 0);
        empty.set_image(0, &picture(), true);
        assert!(empty.slices.iter().all(|d| !d.has_cover && d.parts == 0));
    }

    #[test]
    fn neighbours_get_different_shapes() {
        for id in ["daily", "artist:1", "x", ""] {
            let shape = pick_shape(id, None);
            assert_ne!(pick_shape(id, Some(shape)), shape);
            assert!(shape < SHAPES.len());
        }
    }

    #[test]
    fn second_batch_updates_cards_in_place() {
        let mut rows = Rows::default();
        rows.update(vec![
            mix("daily", MixKind::Daily, &["a", "b"], &["Blur"]),
            mix("old", MixKind::Rewind, &["c"], &[]),
            mix("night", MixKind::PartOfDay { part: DayPart::Night }, &["d"], &[]),
        ]);
        assert_eq!(ids(&rows), ["daily", "old", "night"]);
        rows.rows[0].art.set_image(0, &picture(), true);
        let slices = rows.rows[0].art.slices.clone();
        let night = rows.rows[2].art.slices.clone();

        // пришли треки из сети: новый микс в начале, «old» пропал, у «daily» добавилась обложка
        rows.update(vec![
            mix("new", MixKind::Discover, &[], &[]),
            mix("night", MixKind::PartOfDay { part: DayPart::Night }, &["d"], &["Can"]),
            mix("daily", MixKind::Daily, &["b", "a", "e"], &["Blur"]),
        ]);
        assert_eq!(ids(&rows), ["new", "night", "daily"]);
        assert!(Rc::ptr_eq(&rows.rows[2].art.slices, &slices), "столбики карточки пересозданы");
        assert!(Rc::ptr_eq(&rows.rows[1].art.slices, &night));
        // загруженная обложка «a» осталась на экране и переехала на своё новое место
        assert_eq!(slices.iter().map(|d| d.has_cover).collect::<Vec<_>>(), [false, false, true, false]);
        assert_eq!(rows.model.row_data(1).unwrap().subtitle, "Can");

        rows.update(Vec::new());
        assert!(ids(&rows).is_empty());
    }
}
