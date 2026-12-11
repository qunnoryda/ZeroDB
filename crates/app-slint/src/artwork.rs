//! Обложки в памяти UI: один LRU декодированных буферов с бюджетом в байтах
//! и пул из двух потоков декодирования. Оригиналы не декодируются — только готовые миниатюры.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

pub const BUDGET_BYTES: usize = 32 * 1024 * 1024;
const WORKERS: usize = 2;

/// Где показывается обложка. Индексы — в соответствующей модели презентера.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    Track(usize),
    Album(usize),
    Search(usize),
    Favorite(usize),
    History(usize),
    Queue(usize),
    Now,
    /// Большая обложка экрана «Сейчас играет» (512 px).
    NowLarge,
    AlbumHeader,
    /// Аватар строки на экране «Исполнители» (64 px).
    ArtistAvatar(usize),
    /// Плитка альбома на странице исполнителя (256 px).
    ArtistAlbum(usize),
    /// Строка трека на странице исполнителя (64 px).
    ArtistTrack(usize),
    /// Аватар 184 px в подложке страницы исполнителя (256 px); его же цвет задаёт подложку.
    ArtistHeader,
    /// Плитка плейлиста на экране «Плейлисты» (256 px).
    PlaylistTile(usize),
    /// Слот мозаики экрана «Плейлист» (256 px, до 4 слотов).
    PlaylistCover(usize),
    /// Строка плейлиста (64 px).
    PlaylistTrack(usize),
    /// «Главная»: плитка плейлиста, аватар исполнителя, лайкнутая и недавняя песня (256 px).
    HomePlaylist(usize),
    HomeArtist(usize),
    HomeLiked(usize),
    HomeRecent(usize),
    /// «Главная» 2.0: обложка нового релиза и строки «Давно не слушали» (256 px).
    HomeRelease(usize),
    HomeForgotten(usize),
    /// Плитка исполнителя на вкладке «Всё» экрана поиска (128 px).
    SearchTile(usize),
    /// Плитка альбома на вкладке «Всё» экрана поиска (256 px).
    SearchAlbumTile(usize),
    /// Плитка сохранённого релиза в «Избранном» (256 px).
    SavedAlbum(usize),
    /// Страница исполнителя, данные из сети: популярный трек (64 px), плитки релизов (256 px).
    OnlineTop(usize),
    OnlineLatest(usize),
    OnlineAlbum(usize),
    /// Сайдбар: обложка закреплённого и недавнего пункта (64 px, показывается 24 px).
    SidebarPinned(usize),
    SidebarRecent(usize),
}

pub type Key = (String, u16);

pub struct Decoded {
    pub key: Key,
    pub pixels: Option<SharedPixelBuffer<Rgba8Pixel>>,
    /// Средний цвет миниатюры 0xRRGGBB (для подложки альбома).
    pub average_rgb: u32,
}

struct Entry {
    image: Image,
    bytes: usize,
    tick: u64,
    targets: Vec<Target>,
    average_rgb: u32,
}

struct Shared {
    jobs: Mutex<(VecDeque<(Key, PathBuf)>, bool)>,
    cv: Condvar,
}

pub struct Artwork {
    cache: HashMap<Key, Entry>,
    pending: HashMap<Key, Vec<Target>>,
    used: usize,
    tick: u64,
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}

impl Artwork {
    /// `deliver` вызывается в потоке декодирования; он должен переслать результат в UI-поток.
    pub fn new(deliver: Arc<dyn Fn(Decoded) + Send + Sync>) -> Self {
        let shared = Arc::new(Shared { jobs: Mutex::new((VecDeque::new(), false)), cv: Condvar::new() });
        let workers = (0..WORKERS)
            .map(|i| {
                let shared = shared.clone();
                let deliver = deliver.clone();
                std::thread::Builder::new()
                    .name(format!("artwork-{i}"))
                    .spawn(move || worker(shared, deliver))
                    .expect("artwork thread")
            })
            .collect();
        Self { cache: HashMap::new(), pending: HashMap::new(), used: 0, tick: 0, shared, workers }
    }

    /// Вернуть картинку из кеша или поставить декодирование в очередь.
    pub fn request(&mut self, key: Key, path: impl FnOnce() -> Option<PathBuf>, target: Target) -> Option<(Image, u32)> {
        self.tick += 1;
        if let Some(e) = self.cache.get_mut(&key) {
            e.tick = self.tick;
            if !e.targets.contains(&target) {
                e.targets.push(target);
            }
            return Some((e.image.clone(), e.average_rgb));
        }
        if let Some(waiters) = self.pending.get_mut(&key) {
            if !waiters.contains(&target) {
                waiters.push(target);
            }
            return None;
        }
        let path = path()?;
        self.pending.insert(key.clone(), vec![target]);
        let mut q = self.shared.jobs.lock().unwrap();
        // LIFO: последние запрошенные (видимые сейчас) декодируются первыми.
        q.0.push_back((key, path));
        self.shared.cv.notify_one();
        None
    }

    /// Принять результат. Возвращает (кому показать, у кого убрать из-за вытеснения).
    pub fn complete(&mut self, d: Decoded) -> (Vec<Target>, Option<(Image, u32)>, Vec<Target>) {
        let targets = self.pending.remove(&d.key).unwrap_or_default();
        let Some(pixels) = d.pixels else { return (Vec::new(), None, Vec::new()) };
        let bytes = pixels.width() as usize * pixels.height() as usize * 4;
        let image = Image::from_rgba8(pixels);
        self.tick += 1;
        self.used += bytes;
        self.cache.insert(
            d.key.clone(),
            Entry { image: image.clone(), bytes, tick: self.tick, targets: targets.clone(), average_rgb: d.average_rgb },
        );
        let mut evicted = Vec::new();
        while self.used > BUDGET_BYTES && self.cache.len() > 1 {
            let oldest = self
                .cache
                .iter()
                .filter(|(k, _)| **k != d.key)
                .min_by_key(|(_, e)| e.tick)
                .map(|(k, _)| k.clone());
            let Some(k) = oldest else { break };
            if let Some(e) = self.cache.remove(&k) {
                self.used -= e.bytes;
                evicted.extend(e.targets);
            }
        }
        (targets, Some((image, d.average_rgb)), evicted)
    }

    /// Строка/цель больше не показывает обложку (модель пересоздана).
    pub fn forget_targets(&mut self, pred: impl Fn(&Target) -> bool) {
        for e in self.cache.values_mut() {
            e.targets.retain(|t| !pred(t));
        }
        for w in self.pending.values_mut() {
            w.retain(|t| !pred(t));
        }
    }

    /// Освободить всё (свёрнутое окно). Возвращает цели, у которых надо убрать картинки.
    pub fn clear(&mut self) -> Vec<Target> {
        self.shared.jobs.lock().unwrap().0.clear();
        self.pending.clear();
        self.used = 0;
        self.cache.drain().flat_map(|(_, e)| e.targets).collect()
    }
}

impl Drop for Artwork {
    fn drop(&mut self) {
        self.shared.jobs.lock().unwrap().1 = true;
        self.shared.cv.notify_all();
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

fn worker(shared: Arc<Shared>, deliver: Arc<dyn Fn(Decoded) + Send + Sync>) {
    loop {
        let job = {
            let mut q = shared.jobs.lock().unwrap();
            loop {
                if q.1 {
                    return;
                }
                if let Some(j) = q.0.pop_back() {
                    break j;
                }
                q = shared.cv.wait(q).unwrap();
            }
        };
        let (key, path) = job;
        let (pixels, average_rgb) = match image::open(&path) {
            Ok(img) => {
                let rgba = img.to_rgba8();
                let (w, h) = rgba.dimensions();
                let avg = average(rgba.as_raw());
                (Some(SharedPixelBuffer::clone_from_slice(rgba.as_raw(), w, h)), avg)
            }
            Err(e) => {
                log::warn!("обложка {} не декодирована: {e}", path.display());
                (None, 0)
            }
        };
        deliver(Decoded { key, pixels, average_rgb });
    }
}

fn average(rgba: &[u8]) -> u32 {
    let (mut r, mut g, mut b, mut n) = (0u64, 0u64, 0u64, 0u64);
    for px in rgba.as_chunks::<4>().0.iter().step_by(7) {
        r += px[0] as u64;
        g += px[1] as u64;
        b += px[2] as u64;
        n += 1;
    }
    if n == 0 {
        return 0;
    }
    (((r / n) as u32) << 16) | (((g / n) as u32) << 8) | (b / n) as u32
}
