//! «Моя волна»: блок на «Главной», панель настройки и кнопка «Не нравится» (ui/wave.slint).
//!
//! Поток подбирает ядро (`UiCommand::Wave`, `CoreEvent::Wave`); здесь — состояние кнопки, подписи и обложки на кольцах.

use std::f32::consts::TAU;
use std::fmt::Write;
use std::rc::Rc;
use std::time::{Duration, Instant};

use core_model::i18n::tr;
use core_model::*;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use super::{Presenter, TILE_COVER_PX};
use crate::artwork::Target;
use crate::{AppWindow, ArtistData, WaveActions, WaveCoverData, WavePoint, with_presenter};

const PAGE_HOME: i32 = 13;
/// Миниатюра для обложки до 64 px; при крупном масштабе экрана нужна побольше.
const COVER_PX: u16 = 128;
/// Во столько раз обложка крупнее круга: чёрные полосы миниатюр видео остаются за краем.
const COVER_ZOOM: f32 = 1.35;
/// Ядро не ответило на «Включить»: кнопка снова доступна.
const START_WAIT: Duration = Duration::from_secs(3);
/// Второй щелчок двойного нажатия «Не нравится» пришёлся бы уже на следующий трек.
const DISLIKE_GAP: Duration = Duration::from_millis(600);

// ===================================================================== подписи

fn activity_label(a: WaveActivity) -> String {
    match a {
        WaveActivity::WakeUp => tr("Просыпаюсь"),
        WaveActivity::Road => tr("В дороге"),
        WaveActivity::Work => tr("Работаю"),
        WaveActivity::Sport => tr("Тренируюсь"),
        WaveActivity::Sleep => tr("Засыпаю"),
    }
}

fn familiarity_label(f: WaveFamiliarity) -> String {
    match f {
        WaveFamiliarity::Favorite => tr("Любимое"),
        WaveFamiliarity::Discover => tr("Незнакомое"),
        WaveFamiliarity::Popular => tr("Популярное"),
    }
}

fn mood_label(m: WaveMood) -> String {
    match m {
        WaveMood::Energetic => tr("Бодрое"),
        WaveMood::Happy => tr("Весёлое"),
        WaveMood::Calm => tr("Спокойное"),
        WaveMood::Sad => tr("Грустное"),
    }
}

/// Подпись под названием: ошибка, выбранные пожелания или подсказка.
fn caption(s: &WaveState) -> String {
    if let Some(e) = &s.error {
        return e.clone();
    }
    let w = &s.settings;
    let chosen: Vec<String> =
        [w.activity.map(activity_label), w.familiarity.map(familiarity_label), w.mood.map(mood_label)].into_iter().flatten().collect();
    if chosen.is_empty() { tr("Бесконечный поток под ваш вкус") } else { chosen.join(" · ") }
}

fn labels<T: Copy>(all: &[T], label: fn(T) -> String) -> ModelRc<SharedString> {
    ModelRc::from(Rc::new(VecModel::from(all.iter().map(|v| label(*v).into()).collect::<Vec<SharedString>>())))
}

fn index_of<T: PartialEq>(all: &[T], v: Option<T>) -> i32 {
    v.and_then(|v| all.iter().position(|x| *x == v)).map_or(-1, |i| i as i32)
}

// ===================================================================== выбор и кнопка

/// Щелчок по пункту: выбрать, а уже выбранный — снять.
fn toggled<T: Copy + PartialEq>(all: &[T], current: Option<T>, index: usize) -> Option<T> {
    all.get(index).copied().filter(|v| Some(*v) != current)
}

/// Пожелания после щелчка: группа 0 — занятие, 1 — знакомство, 2 — настроение.
fn pick(mut s: WaveSettings, group: i32, index: usize) -> WaveSettings {
    match group {
        0 => s.activity = toggled(WaveActivity::ALL, s.activity, index),
        1 => s.familiarity = toggled(WaveFamiliarity::ALL, s.familiarity, index),
        _ => s.mood = toggled(WaveMood::ALL, s.mood, index),
    }
    s
}

/// Центральная кнопка; числа — `WaveActions.button`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Button {
    Play = 0,
    Pause = 1,
    Busy = 2,
}

/// `here` — плеер показывает своё воспроизведение, а не другое устройство.
fn button(busy: bool, active: bool, here: bool, playing: bool) -> Button {
    match (busy, active && here && playing) {
        (true, _) => Button::Busy,
        (_, true) => Button::Pause,
        _ => Button::Play,
    }
}

// ===================================================================== кольца

/// Полуоси колец в долях внешнего.
const RINGS: [f32; 4] = [0.5, 0.66, 0.83, 1.0];
/// Бегущие волны, из которых складывается линия: гребней на круг, высота, оборотов фазы за круг часов (знак —
/// направление), сдвиг от кольца к кольцу. Разные скорости навстречу друг другу: рисунок не повторяется на глазах.
/// Гребней и оборотов — целое число: линия замкнута, а часы переходят через ноль без скачка.
const WAVES: [(f32, f32, f32, f32); 3] = [(5.0, 0.04, -75.0, 0.8), (3.0, 0.025, 46.0, 1.7), (0.0, 0.01, 97.0, -0.9)];
/// Точек на кольцо: по 8 на гребень, между ними — плавные дуги.
const STEPS: usize = 40;

/// Места обложек: кольцо, угол в градусах, размер. Нарочно неровно: обложки сидят на разных линиях, а не по кругу.
/// Плывут все с одной скоростью, поэтому друг на друга не наезжают.
const SEATS: [(usize, f32, f32); 6] =
    [(3, -142.0, 64.0), (3, -28.0, 56.0), (3, 158.0, 52.0), (3, 34.0, 64.0), (2, -84.0, 48.0), (2, 98.0, 52.0)];

/// Точка волнистой линии в долях полуосей внешнего кольца; `flow` — часы волн, 0…1.
fn wave_point(ring: usize, angle: f32, flow: f32) -> (f32, f32) {
    let ring = ring.min(RINGS.len() - 1);
    let bend: f32 = WAVES
        .iter()
        .map(|(crests, height, turns, shift)| height * (crests * angle + turns * flow * TAU + ring as f32 * shift).sin())
        .sum();
    let r = RINGS[ring] * (1.0 + bend);
    (r * angle.cos(), r * angle.sin())
}

/// Контур кольца для `Path` в поле `w`×`h`: замкнутая кривая через точки (Кэтмулл — Ром в виде кубических Безье).
fn ring_path(ring: usize, w: f32, h: f32, rx: f32, ry: f32, flow: f32) -> String {
    let at = |i: usize| {
        let (x, y) = wave_point(ring, (i % STEPS) as f32 / STEPS as f32 * TAU, flow);
        (w / 2.0 + x * rx, h / 2.0 + y * ry)
    };
    let (x, y) = at(0);
    let mut out = format!("M {x:.2} {y:.2}");
    for i in 0..STEPS {
        let (a, b, c, d) = (at(i + STEPS - 1), at(i), at(i + 1), at(i + 2));
        let _ = write!(
            out,
            " C {:.2} {:.2} {:.2} {:.2} {:.2} {:.2}",
            b.0 + (c.0 - a.0) / 6.0,
            b.1 + (c.1 - a.1) / 6.0,
            c.0 - (d.0 - b.0) / 6.0,
            c.1 - (d.1 - b.1) / 6.0,
            c.0,
            c.1
        );
    }
    out.push_str(" Z");
    out
}

/// Какие исполнители попадут на кольца: сначала с обложкой, порядок ряда сохраняется.
fn seated(covers: &[Option<CoverKey>]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..covers.len()).collect();
    order.sort_by_key(|i| covers[*i].is_none());
    order.truncate(SEATS.len());
    order
}

// ===================================================================== презентер

pub(super) struct WaveUi {
    state: WaveState,
    /// «Включить» отправлено, ответа ядра ещё нет: кнопка уже занята.
    starting: Timer,
    disliked: Option<Instant>,
    keys: Vec<Option<CoverKey>>,
    covers: Rc<VecModel<WaveCoverData>>,
}

impl WaveUi {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let s = Self {
            state: WaveState::default(),
            starting: Timer::default(),
            disliked: None,
            keys: Vec::new(),
            covers: Rc::new(VecModel::default()),
        };
        let a = ui.global::<WaveActions>();
        a.set_covers(ModelRc::from(s.covers.clone()));
        a.on_ring_path(|ring, w, h, rx, ry, flow| ring_path(usize::try_from(ring).unwrap_or(0), w, h, rx, ry, flow).into());
        a.on_ring_point(|ring, degrees, flow| {
            let (x, y) = wave_point(usize::try_from(ring).unwrap_or(0), degrees.to_radians(), flow);
            WavePoint { x, y }
        });
        a.on_press(|| with_presenter(|p| p.wave_press()));
        a.on_start(|| with_presenter(|p| p.wave_start()));
        a.on_pick(|group, i| with_presenter(move |p| p.wave_pick(group, i)));
        a.on_reset(|| with_presenter(|p| p.wave_set(WaveSettings::default())));
        a.on_forget(|| with_presenter(|p| p.core.send(UiCommand::Wave(WaveCommand::ForgetDislikes))));
        a.on_dislike(|| with_presenter(|p| p.wave_dislike()));
        a.on_request_cover(|i| with_presenter(move |p| p.request_wave_cover(i)));
        show_labels(ui);
        show_choice(ui, &s.state);
        s
    }
}

/// Подпись и выбранные пункты.
fn show_choice(ui: &AppWindow, s: &WaveState) {
    let a = ui.global::<WaveActions>();
    a.set_caption(caption(s).into());
    a.set_failed(s.error.is_some());
    a.set_activity(index_of(WaveActivity::ALL, s.settings.activity));
    a.set_familiarity(index_of(WaveFamiliarity::ALL, s.settings.familiarity));
    a.set_mood(index_of(WaveMood::ALL, s.settings.mood));
}

/// Названия пунктов. Только при запуске и смене языка: новая модель пересоздаёт кнопки, и нажатая потеряла бы фокус.
fn show_labels(ui: &AppWindow) {
    let a = ui.global::<WaveActions>();
    a.set_activities(labels(WaveActivity::ALL, activity_label));
    a.set_familiarities(labels(WaveFamiliarity::ALL, familiarity_label));
    a.set_moods(labels(WaveMood::ALL, mood_label));
}

impl Presenter {
    pub(super) fn apply_wave(&mut self, ui: &AppWindow, s: WaveState) {
        self.wave.starting.stop();
        self.wave.state = s;
        let a = ui.global::<WaveActions>();
        a.set_active(self.wave.state.active);
        a.set_dislikes(i32::try_from(self.wave.state.dislikes).unwrap_or(i32::MAX));
        show_choice(ui, &self.wave.state);
        self.show_wave_playback(ui);
    }

    /// Подписи и пункты на языке интерфейса.
    pub(super) fn show_wave_texts(&self, ui: &AppWindow) {
        show_labels(ui);
        show_choice(ui, &self.wave.state);
    }

    /// Кнопка и «Не нравится»: зависят и от волны, и от того, что сейчас показывает плеер.
    pub(super) fn show_wave_playback(&self, ui: &AppWindow) {
        let s = &self.wave.state;
        let here = self.other.is_none();
        let a = ui.global::<WaveActions>();
        a.set_button(button(s.loading || self.wave.starting.running(), s.active, here, ui.get_is_playing()) as i32);
        a.set_can_dislike(s.can_dislike && here);
    }

    fn wave_press(&mut self) {
        // Музыка на другом устройстве: пауза ушла бы туда, а волну просят здесь.
        if self.wave.state.active && self.other.is_none() {
            self.toggle_play();
        } else {
            self.wave_start();
        }
    }

    fn wave_start(&mut self) {
        if self.wave.state.loading || self.wave.starting.running() {
            return;
        }
        self.core.send(UiCommand::Wave(WaveCommand::Start));
        self.wave.starting.start(TimerMode::SingleShot, START_WAIT, || {
            with_presenter(|p| {
                p.wave.starting.stop();
                if let Some(ui) = p.ui() {
                    p.show_wave_playback(&ui);
                }
            });
        });
        if let Some(ui) = self.ui() {
            self.show_wave_playback(&ui);
        }
    }

    fn wave_pick(&mut self, group: i32, index: i32) {
        if let Ok(i) = usize::try_from(index) {
            self.wave_set(pick(self.wave.state.settings, group, i));
        }
    }

    /// Выбор виден сразу, не дожидаясь ядра.
    fn wave_set(&mut self, settings: WaveSettings) {
        self.wave.state.settings = settings;
        self.wave.state.error = None;
        if let Some(ui) = self.ui() {
            show_choice(&ui, &self.wave.state);
        }
        self.core.send(UiCommand::Wave(WaveCommand::SetSettings(settings)));
    }

    fn wave_dislike(&mut self) {
        if !self.wave.state.can_dislike || self.wave.disliked.is_some_and(|at| at.elapsed() < DISLIKE_GAP) {
            return;
        }
        self.wave.disliked = Some(Instant::now());
        self.core.send(UiCommand::Wave(WaveCommand::Dislike));
    }

    // ================================================================= обложки

    /// Ряд исполнителей «Главной» сменился: рассадить их по кольцам.
    pub(super) fn rebuild_wave_covers(&mut self, artists: &[ArtistData]) {
        let order = seated(&self.home.artist_covers);
        let keys: Vec<Option<CoverKey>> = order.iter().map(|i| self.home.artist_covers[*i].clone()).collect();
        let same = self.wave.keys == keys
            && order.iter().enumerate().all(|(seat, i)| self.wave.covers.row_data(seat).is_some_and(|d| d.name == artists[*i].name));
        if same {
            return;
        }
        self.artwork.forget_targets(|t| matches!(t, Target::HomeWave(_)));
        let rows = order.iter().zip(SEATS).map(|(i, (ring, degrees, size))| {
            WaveCoverData { name: artists[*i].name.clone(), ring: ring as i32, angle: degrees, size, ..Default::default() }
        });
        self.wave.covers.set_vec(rows.collect::<Vec<_>>());
        self.wave.keys = keys;
    }

    fn request_wave_cover(&mut self, index: i32) {
        let (Some(ui), Ok(i)) = (self.ui(), usize::try_from(index)) else { return };
        if ui.get_page() != PAGE_HOME {
            self.hidden_cover_asks = true;
            return;
        }
        if Self::row_has_cover(self.wave.covers.row_data(i).map(|d| d.has_cover)) {
            return;
        }
        let px = if ui.window().scale_factor() > 1.25 { TILE_COVER_PX } else { COVER_PX };
        if let Some(key) = self.wave_cover_key(i)
            && let Some((img, _)) = self.request(&key, px, Target::HomeWave(i))
        {
            self.set_wave_image(i, img, true);
        }
    }

    pub(super) fn wave_cover_key(&self, i: usize) -> Option<CoverKey> {
        self.wave.keys.get(i)?.clone()
    }

    pub(super) fn set_wave_image(&mut self, i: usize, img: Image, has: bool) {
        if let Some(mut d) = self.wave.covers.row_data(i) {
            d.cover = if has { crate::artwork::circle(&img, COVER_ZOOM) } else { img };
            d.has_cover = has;
            self.wave.covers.set_row_data(i, d);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_choice_has_its_label() {
        let activities: Vec<_> = WaveActivity::ALL.iter().map(|v| (v.code(), activity_label(*v))).collect();
        assert_eq!(
            activities.iter().map(|(c, l)| (*c, l.as_str())).collect::<Vec<_>>(),
            [("wake_up", "Просыпаюсь"), ("road", "В дороге"), ("work", "Работаю"), ("sport", "Тренируюсь"), ("sleep", "Засыпаю")]
        );
        let familiarity: Vec<_> = WaveFamiliarity::ALL.iter().map(|v| (v.code(), familiarity_label(*v))).collect();
        assert_eq!(
            familiarity.iter().map(|(c, l)| (*c, l.as_str())).collect::<Vec<_>>(),
            [("favorite", "Любимое"), ("discover", "Незнакомое"), ("popular", "Популярное")]
        );
        let moods: Vec<_> = WaveMood::ALL.iter().map(|v| (v.code(), mood_label(*v))).collect();
        assert_eq!(
            moods.iter().map(|(c, l)| (*c, l.as_str())).collect::<Vec<_>>(),
            [("energetic", "Бодрое"), ("happy", "Весёлое"), ("calm", "Спокойное"), ("sad", "Грустное")]
        );
    }

    #[test]
    fn caption_shows_hint_wishes_or_error() {
        let mut s = WaveState::default();
        assert_eq!(caption(&s), "Бесконечный поток под ваш вкус");
        s.settings.mood = Some(WaveMood::Calm);
        assert_eq!(caption(&s), "Спокойное");
        s.settings.activity = Some(WaveActivity::Road);
        s.settings.familiarity = Some(WaveFamiliarity::Discover);
        assert_eq!(caption(&s), "В дороге · Незнакомое · Спокойное");
        s.active = true;
        s.loading = true;
        assert_eq!(caption(&s), "В дороге · Незнакомое · Спокойное");
        s.error = Some("Нет сети".into());
        assert_eq!(caption(&s), "Нет сети");
    }

    #[test]
    fn second_click_clears_the_choice() {
        let mut s = pick(WaveSettings::default(), 0, 1);
        assert_eq!(s.activity, Some(WaveActivity::Road));
        s = pick(s, 0, 4);
        s = pick(s, 1, 0);
        s = pick(s, 2, 3);
        assert_eq!(s.encode(), "sleep,favorite,sad", "в группе один выбор, группы не мешают друг другу");
        s = pick(s, 1, 0);
        assert_eq!(s.encode(), "sleep,,sad");
        assert_eq!(index_of(WaveActivity::ALL, s.activity), 4);
        assert_eq!(index_of(WaveFamiliarity::ALL, s.familiarity), -1);
    }

    #[test]
    fn button_follows_the_wave_not_just_the_player() {
        assert_eq!(button(false, false, true, false), Button::Play);
        assert_eq!(button(false, false, true, true), Button::Play, "играет не волна");
        assert_eq!(button(false, true, true, true), Button::Pause);
        assert_eq!(button(false, true, true, false), Button::Play, "волна на паузе");
        assert_eq!(button(false, true, false, true), Button::Play, "играет другое устройство");
        assert_eq!(button(true, false, true, true), Button::Busy);
        assert_eq!(button(true, true, true, true), Button::Busy);
    }

    #[test]
    fn rings_are_closed_and_stay_inside() {
        for (ring, flow) in (0..RINGS.len()).flat_map(|r| (0..50).map(move |t| (r, t as f32 / 50.0))) {
            let path = ring_path(ring, 600.0, 296.0, 256.0, 112.0, flow);
            assert!(path.starts_with("M ") && path.ends_with(" Z"));
            let start: Vec<&str> = path.split(' ').skip(1).take(2).collect();
            let end: Vec<&str> = path.split(' ').rev().skip(1).take(2).collect();
            assert_eq!(start, [end[1], end[0]], "кривая возвращается в начало");
            let n: Vec<f32> = path.split(' ').filter_map(|p| p.parse().ok()).collect();
            assert!(n.chunks(2).all(|p| (0.0..=600.0).contains(&p[0]) && (0.0..=296.0).contains(&p[1])));
        }
    }

    #[test]
    fn waves_move_without_jumps_or_crossings() {
        let radius = |ring, angle: f32, flow| {
            let (x, y) = wave_point(ring, angle, flow);
            x.hypot(y)
        };
        for i in 0..STEPS {
            let angle = i as f32 / STEPS as f32 * TAU;
            assert!((radius(3, angle, 0.0) - radius(3, angle, 1.0)).abs() < 1e-3, "часы перешли через ноль — скачка нет");
            for flow in (0..200).map(|t| t as f32 / 200.0) {
                assert!((1..RINGS.len()).all(|r| radius(r, angle, flow) > radius(r - 1, angle, flow)), "кольца не пересекаются");
            }
        }
        assert_ne!(wave_point(3, 1.0, 0.0), wave_point(3, 1.0, 0.002));
    }

    #[test]
    fn artists_with_covers_take_the_seats_first() {
        let key = |k: &str| Some(CoverKey(k.into()));
        assert_eq!(seated(&[None, key("a"), None, key("b")]), [1, 3, 0, 2]);
        assert_eq!(seated(&vec![key("a"); 20]).len(), SEATS.len());
        assert!(seated(&[]).is_empty());
    }
}
