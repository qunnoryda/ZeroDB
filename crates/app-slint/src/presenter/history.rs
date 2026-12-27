//! Экран «История»: вся история, отбор (дни, время суток, день недели, источник, поиск) и порядок.
//! Ядро присылает строки целиком (`LibraryEvent::AllHistory`), пока экран открыт; отбор — здесь, без запросов.
//! Короткая история (`Presenter::history`, последние 500) остаётся для «Главной» и «Исполнителей».

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use chrono::{DateTime, Datelike, Days, Local, Months, NaiveDate, Timelike};
use core_model::i18n::{tr, trf, trn};
use core_model::*;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use super::home::month_nominative;
use super::home::month_short_genitive;
use super::stats::fmt_listened;
use super::{Presenter, artist_label, format_duration, history_day, history_when};
use crate::artwork::Target;
use crate::{AppWindow, HistoryDayData, HistoryFilter, HistoryRowData};

const PAGE_HISTORY: i32 = 7;
/// Клеток в календаре: 6 недель.
const CALENDAR_CELLS: usize = 42;

/// Меню экрана: номера совпадают с `HistoryFilter.pick(kind, …)` в history.slint.
const KIND_PERIOD: i32 = 0;
const KIND_TIME: i32 = 1;
const KIND_WEEKDAY: i32 = 2;
const KIND_SOURCE: i32 = 3;
const KIND_SHOW: i32 = 4;
const KIND_ORDER: i32 = 5;

/// Порядок вариантов — как в `HistoryFilter.period-items`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Period {
    #[default]
    All,
    Today,
    Yesterday,
    Week,
    Month,
    ThisMonth,
    LastMonth,
    ThisYear,
    /// Дни из календаря (`Filter::from`, `Filter::to`).
    Custom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum TimeOfDay {
    #[default]
    Any,
    Part(DayPart),
    /// `Filter::time_from` и `Filter::time_to`.
    Custom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Show {
    #[default]
    All,
    Liked,
    Finished,
    Unfinished,
    /// Каждая песня один раз — последнее прослушивание.
    Unique,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Order {
    #[default]
    Newest,
    Oldest,
    Title,
    Artist,
    MostPlayed,
    Longest,
    Shortest,
    Source,
}

const PERIODS: [Period; 9] = [
    Period::All,
    Period::Today,
    Period::Yesterday,
    Period::Week,
    Period::Month,
    Period::ThisMonth,
    Period::LastMonth,
    Period::ThisYear,
    Period::Custom,
];
const TIMES: [TimeOfDay; 6] = [
    TimeOfDay::Any,
    TimeOfDay::Part(DayPart::Morning),
    TimeOfDay::Part(DayPart::Day),
    TimeOfDay::Part(DayPart::Evening),
    TimeOfDay::Part(DayPart::Night),
    TimeOfDay::Custom,
];
const SHOWS: [Show; 5] = [Show::All, Show::Liked, Show::Finished, Show::Unfinished, Show::Unique];
const ORDERS: [Order; 8] = [
    Order::Newest,
    Order::Oldest,
    Order::Title,
    Order::Artist,
    Order::MostPlayed,
    Order::Longest,
    Order::Shortest,
    Order::Source,
];

fn index_of<T: PartialEq>(all: &[T], value: &T) -> i32 {
    all.iter().position(|v| v == value).unwrap_or(0) as i32
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Filter {
    period: Period,
    from: Option<NaiveDate>,
    /// `None` при заданном `from` — один день.
    to: Option<NaiveDate>,
    time: TimeOfDay,
    /// Минуты от полуночи; `None` — без границы.
    time_from: Option<u32>,
    time_to: Option<u32>,
    /// 0 — любой, 1 — будни, 2 — выходные, 3…9 — понедельник…воскресенье.
    weekday: usize,
    /// Подпись источника; `None` — любой, пустая — свои файлы.
    source: Option<String>,
    show: Show,
    text: String,
    order: Order,
}

impl Filter {
    /// Дни отбора включительно.
    fn days(&self, today: NaiveDate) -> Option<(NaiveDate, NaiveDate)> {
        let back = |n| today.checked_sub_days(Days::new(n)).unwrap_or(today);
        let month = today.with_day(1).unwrap_or(today);
        match self.period {
            Period::All => None,
            Period::Today => Some((today, today)),
            Period::Yesterday => Some((back(1), back(1))),
            Period::Week => Some((back(6), today)),
            Period::Month => Some((back(29), today)),
            Period::ThisMonth => Some((month, today)),
            Period::LastMonth => {
                Some((month.checked_sub_months(Months::new(1)).unwrap_or(month), month.pred_opt().unwrap_or(month)))
            }
            Period::ThisYear => Some((today.with_ordinal(1).unwrap_or(today), today)),
            Period::Custom => self.from.map(|from| (from, self.to.unwrap_or(from))),
        }
    }

    fn time_matches(&self, at: &DateTime<Local>) -> bool {
        let minute = at.hour() * 60 + at.minute();
        match self.time {
            TimeOfDay::Any => true,
            TimeOfDay::Part(part) => DayPart::from_hour(at.hour()) == part,
            TimeOfDay::Custom => match (self.time_from, self.time_to) {
                (None, None) => true,
                (Some(from), None) => minute >= from,
                (None, Some(to)) => minute < to,
                (Some(from), Some(to)) if from == to => true,
                (Some(from), Some(to)) if from < to => (from..to).contains(&minute),
                // через полночь: 22:00–2:00
                (Some(from), Some(to)) => minute >= from || minute < to,
            },
        }
    }

    fn weekday_matches(&self, at: &DateTime<Local>) -> bool {
        let day = at.weekday().num_days_from_monday() as usize;
        match self.weekday {
            0 => true,
            1 => day < 5,
            2 => day >= 5,
            n => day == n - 3,
        }
    }

    /// Номера подходящих записей в выбранном порядке. `all` — от новых к старым.
    fn apply(&self, all: &[HistoryEntry], today: NaiveDate) -> Vec<usize> {
        let days = self.days(today);
        let words: Vec<String> = self.text.to_lowercase().split_whitespace().map(str::to_owned).collect();
        let mut seen = HashSet::new();
        let mut out: Vec<usize> = all
            .iter()
            .enumerate()
            .filter(|(_, h)| {
                let Some(at) = local(h.played_at_ms) else { return false };
                let day = at.date_naive();
                days.is_none_or(|(from, to)| day >= from && day <= to)
                    && self.time_matches(&at)
                    && self.weekday_matches(&at)
                    && self.source.as_deref().is_none_or(|s| s == source_of(h))
                    && match self.show {
                        Show::All | Show::Unique => true,
                        Show::Liked => h.track.is_favorite,
                        Show::Finished => h.completed,
                        Show::Unfinished => !h.completed,
                    }
                    && (words.is_empty() || {
                        let hay = format!("{} {} {}", h.track.title, h.track.artist, h.track.album).to_lowercase();
                        words.iter().all(|w| hay.contains(w.as_str()))
                    })
                    // последним: «без повторов» — среди подошедших
                    && (self.show != Show::Unique || seen.insert(h.track.recording_id))
            })
            .map(|(i, _)| i)
            .collect();
        // сортировки устойчивые: внутри равных остаётся «сначала новые»
        match self.order {
            Order::Newest => {}
            Order::Oldest => out.reverse(),
            Order::Title => out.sort_by_cached_key(|&i| all[i].track.title.to_lowercase()),
            Order::Artist => out.sort_by_cached_key(|&i| (all[i].track.artist.to_lowercase(), all[i].track.title.to_lowercase())),
            Order::Longest => out.sort_by_key(|&i| std::cmp::Reverse(all[i].listened_ms)),
            Order::Shortest => out.sort_by_key(|&i| all[i].listened_ms),
            Order::Source => out.sort_by_cached_key(|&i| source_of(&all[i]).to_lowercase()),
            Order::MostPlayed => {
                // прослушивания одной песни стоят рядом; счёт — по отобранному, а у «без повторов» — по всей истории
                let mut plays: HashMap<RecordingId, (usize, usize)> = HashMap::new();
                let counted: Vec<usize> = if self.show == Show::Unique { (0..all.len()).collect() } else { out.clone() };
                for i in counted {
                    plays.entry(all[i].track.recording_id).or_insert((0, i)).0 += 1;
                }
                out.sort_by_key(|&i| {
                    let (n, first) = plays[&all[i].track.recording_id];
                    (std::cmp::Reverse(n), first)
                });
            }
        }
        out
    }

    /// Что-то отобрано или порядок не обычный — есть что сбрасывать.
    fn is_active(&self) -> bool {
        *self != Filter::default()
    }

    /// Щелчок по дню: первый — начало (и сразу отбор за один день), второй — конец, третий начинает заново.
    fn pick_day(&mut self, day: NaiveDate) {
        self.period = Period::Custom;
        match (self.from, self.to) {
            (Some(from), None) if day != from => {
                self.from = Some(from.min(day));
                self.to = Some(from.max(day));
            }
            _ => {
                self.from = Some(day);
                self.to = None;
            }
        }
    }
}

fn local(ms: i64) -> Option<DateTime<Local>> {
    DateTime::from_timestamp_millis(ms).map(|t| t.with_timezone(&Local))
}

fn source_of(h: &HistoryEntry) -> &str {
    h.track.source.as_deref().unwrap_or("")
}

/// Время из поля: «18:30», «18.30», «1830», «18». Пусто или не время — `None`.
fn parse_time(text: &str) -> Option<u32> {
    let t = text.trim();
    let (h, m) = match t.split_once([':', '.', ' ', '-']) {
        Some((h, m)) => (h, if m.is_empty() { "0" } else { m }),
        None if t.len() > 2 && t.is_ascii() => t.split_at(t.len() - 2),
        None => (t, "0"),
    };
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    // «до 24:00» — конец суток
    ((h < 24 && m < 60) || (h == 24 && m == 0)).then_some(h * 60 + m)
}

fn short_day(d: NaiveDate, today: NaiveDate) -> String {
    let day = format!("{} {}", d.day(), month_short_genitive(d.month0() as usize));
    if d.year() == today.year() { day } else { format!("{day} {}", d.year()) }
}

pub(super) struct HistoryState {
    all: Vec<HistoryEntry>,
    /// Строки экрана: номера в `all`.
    view: Vec<usize>,
    filter: Filter,
    /// Источники для меню: подписи, пустая — свои файлы.
    sources: Vec<String>,
    /// Первое число месяца в календаре.
    month: NaiveDate,
    days: Rc<VecModel<HistoryDayData>>,
    day_dates: Vec<NaiveDate>,
}

impl HistoryState {
    pub(super) fn new(ui: &AppWindow) -> Self {
        let today = Local::now().date_naive();
        let days = Rc::new(VecModel::default());
        ui.global::<HistoryFilter>().set_days(ModelRc::from(days.clone()));
        Self {
            all: Vec::new(),
            view: Vec::new(),
            filter: Filter::default(),
            sources: Vec::new(),
            month: today.with_day(1).unwrap_or(today),
            days,
            day_dates: Vec::new(),
        }
    }

    fn row(&self, i: usize) -> Option<&HistoryEntry> {
        self.all.get(*self.view.get(i)?)
    }

    pub(super) fn cover_key(&self, i: usize) -> Option<CoverKey> {
        self.row(i)?.track.cover_key.clone()
    }

    /// Новая обложка записи; ответ — строки экрана, которые её показывают.
    pub(super) fn cover_updated(&mut self, id: RecordingId, key: &CoverKey) -> Vec<usize> {
        for h in self.all.iter_mut().filter(|h| h.track.recording_id == id) {
            h.track.cover_key = Some(key.clone());
        }
        (0..self.view.len()).filter(|&i| self.row(i).is_some_and(|h| h.track.recording_id == id)).collect()
    }

    pub(super) fn set_favorite(&mut self, id: i64, favorite: bool) {
        for h in self.all.iter_mut().filter(|h| h.track.recording_id.0 == id) {
            h.track.is_favorite = favorite;
        }
    }
}

impl Presenter {
    /// Экран открыт или история изменилась под ним: взять её целиком.
    fn request_all_history(&self) {
        self.core.send(UiCommand::Library(LibraryCommand::ListAllHistory));
    }

    pub fn history_opened(&mut self) {
        self.request_all_history();
    }

    /// Ядро прислало последние записи. На открытом экране нужна вся история, иначе хватает этого до его открытия.
    pub(super) fn history_changed(&mut self, ui: &AppWindow) {
        if ui.get_page() == PAGE_HISTORY {
            self.request_all_history();
        } else {
            let rows = self.history.clone();
            self.set_all_history(rows);
        }
    }

    pub(super) fn set_all_history(&mut self, rows: Vec<HistoryEntry>) {
        let mut sources: Vec<String> = rows.iter().map(|h| source_of(h).to_owned()).collect::<HashSet<_>>().into_iter().collect();
        sources.sort_by_key(|s| s.to_lowercase());
        // выбранного источника больше нет: отбор по нему снимается, но не раньше, чем пришла вся история
        if let Some(s) = &self.history_view.filter.source
            && !sources.contains(s)
        {
            sources.push(s.clone());
        }
        self.history_view.sources = sources;
        self.history_view.all = rows;
        self.refresh_history_view();
        self.refresh_history_calendar();
    }

    /// Пересобрать строки экрана по отбору и порядку.
    pub(super) fn refresh_history_view(&mut self) {
        self.artwork.forget_targets(|t| matches!(t, Target::History(_)));
        let now = Local::now();
        let state = &self.history_view;
        let by_date = matches!(state.filter.order, Order::Newest | Order::Oldest);
        let view = state.filter.apply(&state.all, now.date_naive());
        let mut last_day = String::new();
        let mut listened = 0u64;
        let data: Vec<HistoryRowData> = view
            .iter()
            .map(|&i| {
                let h = &state.all[i];
                listened += h.listened_ms;
                let day = history_day(h.played_at_ms, now);
                let when = history_when(h, now);
                HistoryRowData {
                    recording_id: h.track.recording_id.0 as i32,
                    title: h.track.title.as_str().into(),
                    artist: artist_label(&h.track.artist).into(),
                    duration: format_duration(h.track.duration_ms.map(u64::from)).into(),
                    // не по дате — дни идут вперемешку, день стоит в самой строке
                    played_at: if by_date { when.into() } else { format!("{day}, {when}").into() },
                    day: if by_date && day != last_day {
                        last_day.clone_from(&day);
                        day.into()
                    } else {
                        SharedString::default()
                    },
                    cover: Image::default(),
                    has_cover: false,
                    favorite: h.track.is_favorite,
                    playing: false,
                }
            })
            .collect();
        self.history_view.view = view;
        self.history_playing = self.history_playing_index();
        let mut data = data;
        if let Some(d) = self.history_playing.and_then(|i| data.get_mut(i)) {
            d.playing = true;
        }
        self.history_model.set_vec(data);
        if let Some(ui) = self.ui() {
            self.show_history_filter(&ui, now.date_naive(), listened);
        }
    }

    fn show_history_filter(&self, ui: &AppWindow, today: NaiveDate, listened: u64) {
        let HistoryState { all, view, filter, sources, .. } = &self.history_view;
        let g = ui.global::<HistoryFilter>();
        g.set_total(all.len() as i32);
        let plays = trn(all.len() as i64, "{n} прослушивание", "{n} прослушивания", "{n} прослушиваний");
        let time = fmt_listened(i64::try_from(listened).unwrap_or(i64::MAX));
        g.set_summary(
            if all.is_empty() {
                plays
            } else if view.len() == all.len() {
                format!("{plays} · {time}")
            } else {
                format!("{} · {time}", trf("Показано {} из {}", &[&view.len(), &all.len()]))
            }
            .into(),
        );
        g.set_active(filter.is_active());
        g.set_period(index_of(&PERIODS, &filter.period));
        g.set_time(index_of(&TIMES, &filter.time));
        g.set_weekday(filter.weekday as i32);
        g.set_show(index_of(&SHOWS, &filter.show));
        g.set_order(index_of(&ORDERS, &filter.order));
        g.set_custom_period(
            match (filter.from, filter.to) {
                (Some(a), Some(b)) => format!("{} – {}", short_day(a, today), short_day(b, today)),
                (Some(a), None) => short_day(a, today),
                _ => String::new(),
            }
            .into(),
        );
        let mut items = vec![SharedString::from(tr("Любой источник"))];
        items.extend(sources.iter().map(|s| if s.is_empty() { tr("Локально").into() } else { SharedString::from(s.as_str()) }));
        g.set_source(filter.source.as_ref().and_then(|s| sources.iter().position(|x| x == s)).map_or(0, |i| i as i32 + 1));
        g.set_source_items(ModelRc::new(VecModel::from(items)));
    }

    /// Самая новая запись играющего трека среди строк экрана: если он звучал несколько раз, подсвечена она одна.
    pub(super) fn history_playing_index(&self) -> Option<usize> {
        let active = self.active_recording?;
        let state = &self.history_view;
        // `all` идёт от новых к старым: меньший номер — новее
        (0..state.view.len())
            .filter(|&i| state.all[state.view[i]].track.recording_id == active)
            .min_by_key(|&i| state.view[i])
    }

    fn history_filter_changed(&mut self) {
        self.refresh_history_view();
        if let Some(ui) = self.ui() {
            let g = ui.global::<HistoryFilter>();
            g.set_revision(g.get_revision().wrapping_add(1));
        }
    }

    pub fn history_pick(&mut self, kind: i32, index: i32) {
        let i = usize::try_from(index).unwrap_or(0);
        let state = &mut self.history_view;
        match kind {
            KIND_PERIOD => {
                let period = PERIODS.get(i).copied().unwrap_or_default();
                if period == Period::Custom {
                    self.open_history_calendar();
                    return;
                }
                state.filter.period = period;
                state.filter.from = None;
                state.filter.to = None;
            }
            KIND_TIME => state.filter.time = TIMES.get(i).copied().unwrap_or_default(),
            KIND_WEEKDAY => state.filter.weekday = i.min(9),
            KIND_SOURCE => state.filter.source = i.checked_sub(1).and_then(|i| state.sources.get(i).cloned()),
            KIND_SHOW => state.filter.show = SHOWS.get(i).copied().unwrap_or_default(),
            KIND_ORDER => state.filter.order = ORDERS.get(i).copied().unwrap_or_default(),
            _ => return,
        }
        self.history_filter_changed();
        self.refresh_history_calendar();
    }

    /// Поля поиска и времени изменились.
    pub fn history_text_edited(&mut self) {
        let Some(ui) = self.ui() else { return };
        let g = ui.global::<HistoryFilter>();
        let f = &mut self.history_view.filter;
        let next = (g.get_query().trim().to_owned(), parse_time(&g.get_time_from()), parse_time(&g.get_time_to()));
        if next == (f.text.clone(), f.time_from, f.time_to) {
            return;
        }
        (f.text, f.time_from, f.time_to) = next;
        self.history_filter_changed();
    }

    pub fn history_reset(&mut self) {
        self.history_view.filter = Filter::default();
        if let Some(ui) = self.ui() {
            let g = ui.global::<HistoryFilter>();
            g.set_query(SharedString::default());
            g.set_time_from(SharedString::default());
            g.set_time_to(SharedString::default());
        }
        self.history_filter_changed();
        self.refresh_history_calendar();
    }

    fn open_history_calendar(&mut self) {
        let f = &self.history_view.filter;
        let day = f.to.or(f.from).unwrap_or_else(|| Local::now().date_naive());
        self.history_view.month = day.with_day(1).unwrap_or(day);
        self.refresh_history_calendar();
        if let Some(ui) = self.ui() {
            ui.global::<HistoryFilter>().set_calendar_open(true);
        }
    }

    pub fn history_shift_month(&mut self, by: i32) {
        let step = Months::new(by.unsigned_abs());
        let m = self.history_view.month;
        let next = if by < 0 { m.checked_sub_months(step) } else { m.checked_add_months(step) };
        if let Some(next) = next.filter(|n| *n <= Local::now().date_naive()) {
            self.history_view.month = next;
            self.refresh_history_calendar();
        }
    }

    pub fn history_pick_day(&mut self, cell: i32) {
        let Some(&day) = usize::try_from(cell).ok().and_then(|i| self.history_view.day_dates.get(i)) else { return };
        if day > Local::now().date_naive() {
            return;
        }
        self.history_view.filter.pick_day(day);
        self.history_filter_changed();
        self.refresh_history_calendar();
    }

    pub(super) fn refresh_history_calendar(&mut self) {
        let Some(ui) = self.ui() else { return };
        let today = Local::now().date_naive();
        let state = &mut self.history_view;
        let month = state.month;
        let first = month.checked_sub_days(Days::new(u64::from(month.weekday().num_days_from_monday()))).unwrap_or(month);
        let dates: Vec<NaiveDate> = first.iter_days().take(CALENDAR_CELLS).collect();
        let played: HashSet<NaiveDate> =
            state.all.iter().filter_map(|h| local(h.played_at_ms)).map(|t| t.date_naive()).filter(|d| dates.contains(d)).collect();
        let range = (state.filter.period == Period::Custom).then(|| state.filter.days(today)).flatten();
        let cells: Vec<HistoryDayData> = dates
            .iter()
            .map(|d| HistoryDayData {
                day: d.day() as i32,
                // подпись для экранного диктора и проверок
                label: history_day_label(*d).into(),
                in_month: d.month() == month.month(),
                played: played.contains(d),
                edge: range.is_some_and(|(a, b)| *d == a || *d == b),
                inside: range.is_some_and(|(a, b)| *d >= a && *d <= b),
                today: *d == today,
                future: *d > today,
            })
            .collect();
        state.day_dates = dates;
        // клетки остаются на месте: щелчок и наведение на них не прерываются
        if state.days.row_count() == cells.len() {
            for (i, cell) in cells.into_iter().enumerate() {
                state.days.set_row_data(i, cell);
            }
        } else {
            state.days.set_vec(cells);
        }
        let g = ui.global::<HistoryFilter>();
        g.set_month(trf("{} {}", &[&month_nominative(month.month0() as usize), &month.year()]).into());
        g.set_can_next(month.checked_add_months(Months::new(1)).is_some_and(|n| n <= today));
    }

    // ----- строки

    /// Строка истории: играет только этот трек (как результат поиска), очередь не меняется.
    pub fn play_history_row(&self, index: usize) {
        if let Some(h) = self.history_view.row(index) {
            self.play_history_recording(h.track.recording_id);
        }
    }

    /// «Убрать из истории» в меню строки (`index` — номер строки экрана).
    pub fn remove_history_entry(&self, index: i32) {
        let Some(h) = usize::try_from(index).ok().and_then(|i| self.history_view.row(i)) else { return };
        self.core.send(UiCommand::Library(LibraryCommand::RemoveHistoryEntry {
            recording_id: h.track.recording_id,
            played_at_ms: h.played_at_ms,
        }));
    }

    pub fn request_history_cover(&mut self, index: usize) {
        if Self::row_has_cover(self.history_model.row_data(index).map(|d| d.has_cover)) {
            return;
        }
        if let Some(key) = self.history_view.cover_key(index)
            && let Some((img, _)) = self.request(&key, super::ROW_COVER_PX, Target::History(index))
        {
            self.set_target_image(Target::History(index), Some(img));
        }
    }
}

fn history_day_label(d: NaiveDate) -> String {
    format!("{} {} {}", d.day(), super::month_genitive(d.month0() as usize), d.year())
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn day(m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, m, d).unwrap()
    }

    fn entry(id: i64, title: &str, (m, d, h, mi): (u32, u32, u32, u32)) -> HistoryEntry {
        HistoryEntry {
            track: LibraryTrackRow {
                recording_id: RecordingId(id),
                candidate_id: CandidateId(id),
                title: title.into(),
                artist: "Дора".into(),
                album: String::new(),
                duration_ms: Some(200_000),
                cover_key: None,
                is_favorite: false,
                source: None,
                rating: 0,
                year: None,
                disc_no: None,
                track_no: None,
                added_at_ms: 0,
                plays: 0,
            },
            played_at_ms: Local.with_ymd_and_hms(2026, m, d, h, mi, 0).unwrap().timestamp_millis(),
            listened_ms: 100_000,
            completed: true,
        }
    }

    /// 27 декабря 2026 — воскресенье.
    fn sample() -> Vec<HistoryEntry> {
        vec![
            entry(1, "Б", (12, 27, 23, 30)),
            entry(2, "А", (12, 27, 0, 0)),
            entry(1, "Б", (12, 26, 23, 59)),
            entry(3, "В", (12, 21, 18, 0)),
            entry(1, "Б", (12, 20, 9, 0)),
            entry(4, "Г", (11, 30, 1, 30)),
        ]
    }

    fn run(f: Filter) -> Vec<usize> {
        f.apply(&sample(), day(12, 27))
    }

    #[test]
    fn periods_use_whole_local_days() {
        let of = |period| run(Filter { period, ..Default::default() });
        assert_eq!(of(Period::All).len(), 6);
        assert_eq!(of(Period::Today), [0, 1], "полночь — уже сегодня");
        assert_eq!(of(Period::Yesterday), [2]);
        assert_eq!(of(Period::Week), [0, 1, 2, 3], "сегодня и 6 дней до него");
        assert_eq!(of(Period::ThisMonth), [0, 1, 2, 3, 4]);
        assert_eq!(of(Period::LastMonth), [5]);
    }

    #[test]
    fn calendar_picks_one_day_then_a_range() {
        let mut f = Filter::default();
        f.pick_day(day(12, 26));
        assert_eq!(run(f.clone()), [2], "первый щелчок — один день");
        f.pick_day(day(12, 20));
        assert_eq!((f.from, f.to), (Some(day(12, 20)), Some(day(12, 26))), "концы меняются местами");
        assert_eq!(run(f.clone()), [2, 3, 4]);
        f.pick_day(day(12, 27));
        assert_eq!((f.from, f.to), (Some(day(12, 27)), None), "третий щелчок начинает заново");
    }

    #[test]
    fn time_of_day_from_to_and_over_midnight() {
        let of = |from: &str, to: &str| {
            run(Filter { time: TimeOfDay::Custom, time_from: parse_time(from), time_to: parse_time(to), ..Default::default() })
        };
        assert_eq!(of("18:00", ""), [0, 2, 3], "после 18:00");
        assert_eq!(of("", "9:00"), [1, 5], "до 9:00, сама граница не входит");
        assert_eq!(of("9", "19"), [3, 4]);
        assert_eq!(of("23:00", "2:00"), [0, 1, 2, 5], "через полночь");
        assert_eq!(of("", "").len(), 6);
        let night = run(Filter { time: TimeOfDay::Part(DayPart::Night), ..Default::default() });
        assert_eq!(night, [0, 1, 2, 5]);
    }

    #[test]
    fn typed_time_is_forgiving() {
        assert_eq!(parse_time("18:30"), Some(1110));
        assert_eq!(parse_time("1830"), Some(1110));
        assert_eq!(parse_time(" 7.05 "), Some(425));
        assert_eq!(parse_time("7"), Some(420));
        assert_eq!(parse_time("24:00"), Some(1440));
        for bad in ["", "25", "12:60", "полдень", "24:01"] {
            assert_eq!(parse_time(bad), None, "{bad}");
        }
    }

    #[test]
    fn weekdays() {
        let of = |weekday| run(Filter { weekday, ..Default::default() });
        assert_eq!(of(1), [3, 5], "понедельники 21 декабря и 30 ноября");
        assert_eq!(of(2), [0, 1, 2, 4]);
        assert_eq!(of(3), [3, 5]);
        assert_eq!(of(9), [0, 1, 4], "воскресенье");
    }

    #[test]
    fn show_source_and_text() {
        let mut all = sample();
        all[1].track.source = Some("Deezer".into());
        all[1].track.is_favorite = true;
        all[3].completed = false;
        let of = |f: Filter| f.apply(&all, day(12, 27));
        assert_eq!(of(Filter { source: Some("Deezer".into()), ..Default::default() }), [1]);
        assert_eq!(of(Filter { source: Some(String::new()), ..Default::default() }).len(), 5);
        assert_eq!(of(Filter { show: Show::Liked, ..Default::default() }), [1]);
        assert_eq!(of(Filter { show: Show::Unfinished, ..Default::default() }), [3]);
        assert_eq!(of(Filter { show: Show::Unique, ..Default::default() }), [0, 1, 3, 5]);
        assert_eq!(of(Filter { text: "ДОРА в".into(), ..Default::default() }), [3]);
    }

    #[test]
    fn orders() {
        let mut all = sample();
        all[4].listened_ms = 200_000;
        let of = |order| Filter { order, ..Default::default() }.apply(&all, day(12, 27));
        assert_eq!(of(Order::Oldest), [5, 4, 3, 2, 1, 0]);
        assert_eq!(of(Order::Title), [1, 0, 2, 4, 3, 5]);
        assert_eq!(of(Order::MostPlayed), [0, 2, 4, 1, 3, 5]);
        assert_eq!(of(Order::Longest)[0], 4);
        assert_eq!(of(Order::Shortest)[5], 4);
    }
}
