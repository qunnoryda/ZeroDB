//! Общие генераторы для `gen_library` и `bench_fts`: детерминированный PRNG и словари.
#![allow(dead_code)]

use core_model::ScannedTrack;

/// xorshift64* — без внешних зависимостей, одинаковая последовательность при одинаковом seed.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    pub fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

pub const LATIN: &[&str] = &[
    "night", "river", "light", "shadow", "silver", "dream", "ocean", "fire", "winter", "summer",
    "road", "city", "heart", "moon", "star", "rain", "wind", "glass", "echo", "stone", "golden",
    "broken", "lost", "wild", "soft", "midnight", "paper", "garden", "letter", "mirror", "thunder",
    "velvet", "horizon", "engine", "harbor", "lantern", "meadow", "pilgrim", "static", "neon",
    "orbit", "vinyl", "canyon", "compass", "daylight", "ember", "falcon", "gravity", "hollow",
    "island", "jade", "kingdom", "ladder", "marble", "nomad", "oracle", "paradise", "quartz",
    "ritual", "saturn", "tundra", "violet", "whisper", "zenith", "atlas", "bloom", "cinder",
    "drift", "feather", "glow", "haze", "iris", "junction", "kite", "lullaby", "mosaic", "nova",
    "opal", "prism", "quiet", "rhythm", "tide", "vapor", "wave", "love", "time", "blue", "red",
    "black", "white", "dark", "bright", "sun", "sky", "home", "song", "dance", "the", "of", "and",
];

pub const CYRILLIC: &[&str] = &[
    "ночь", "река", "свет", "тень", "серебро", "сон", "океан", "огонь", "зима", "лето", "дорога",
    "город", "сердце", "луна", "звезда", "дождь", "ветер", "стекло", "эхо", "камень", "золотой",
    "потерянный", "дикий", "мягкий", "бумага", "сад", "письмо", "зеркало", "гром", "бархат",
    "горизонт", "двигатель", "фонарь", "луг", "статика", "неон", "орбита", "винил", "каньон",
    "рассвет", "пепел", "остров", "королевство", "лестница", "мрамор", "кочевник", "тишина",
    "ритм", "море", "небо", "домой", "песня", "танец", "любовь", "время", "синий", "чёрный",
    "белый", "кирпич", "ветка", "тихий",
];

pub const CJK: &[&str] = &[
    "夜", "海", "光", "风", "雨", "星", "月", "影", "梦", "城", "心", "声", "花", "雪", "夏", "冬",
    "路", "灯", "火", "山", "云", "歌", "空", "夜光", "星空", "大海", "未来", "故乡", "时光",
    "孤独", "春天",
];

pub const VERSION_TAGS: &[&str] = &[
    "(Live)",
    "(Remix)",
    "(Remaster 2011)",
    "(Acoustic)",
    "(Radio Edit)",
    "(Instrumental)",
    "(Live at Berlin)",
];

/// Случайное слово: ~62 % латиница, ~26 % кириллица, ~12 % CJK.
pub fn word(rng: &mut Rng) -> &'static str {
    let r = rng.below(100);
    if r < 62 {
        rng.pick(LATIN)
    } else if r < 88 {
        rng.pick(CYRILLIC)
    } else {
        rng.pick(CJK)
    }
}

fn cap(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Название трека: 1–4 слова, иногда с пометкой версии.
pub fn title(rng: &mut Rng) -> String {
    let n = 1 + rng.below(4);
    let words: Vec<String> = (0..n).map(|_| cap(word(rng))).collect();
    let mut t = words.join(" ");
    if rng.below(100) < 15 {
        t.push(' ');
        t.push_str(rng.pick(VERSION_TAGS));
    }
    t
}

/// Имя исполнителя по индексу (детерминированно от индекса).
pub fn artist_name(index: usize) -> String {
    let mut rng = Rng::new(0xA471_0000 + index as u64);
    let n = 1 + rng.below(2);
    let words: Vec<String> = (0..n).map(|_| cap(word(&mut rng))).collect();
    let name = words.join(" ");
    if rng.below(100) < 10 { format!("The {name}") } else { name }
}

/// Название альбома по индексу (детерминированно от индекса).
pub fn album_name(index: usize) -> String {
    let mut rng = Rng::new(0xA1B0_0000 + index as u64);
    let n = 1 + rng.below(3);
    let words: Vec<String> = (0..n).map(|_| cap(word(&mut rng))).collect();
    let name = words.join(" ");
    if rng.below(100) < 8 { format!("{name} (Deluxe Edition)") } else { name }
}

pub fn artist_count(n_tracks: usize) -> usize {
    (n_tracks / 60).max(1)
}

pub fn album_count(n_tracks: usize) -> usize {
    n_tracks.div_ceil(12).max(1)
}

/// Синтетический трек `i` из библиотеки на `n_tracks` треков. Путь уникален, файла на диске нет.
pub fn make_track(i: usize, n_tracks: usize) -> ScannedTrack {
    let artists = artist_count(n_tracks);
    let album_idx = i / 12;
    let album_artist = artist_name(album_idx % artists);
    let mut rng = Rng::new(0x5EED_0000 + i as u64);
    let title = title(&mut rng);
    let artist = if rng.below(100) < 10 {
        format!("{album_artist} feat. {}", artist_name(rng.below(artists)))
    } else {
        album_artist.clone()
    };
    let album = album_name(album_idx);
    let duration_ms = 120_000 + rng.below(300_000) as u32;
    let track_no = (i % 12) as u32 + 1;
    let path = format!(
        r"Z:\synthetic\{}\{:03} {}\{:02} {} [{:06}].flac",
        album_artist.replace('\\', "_"),
        album_idx % 1000,
        album.replace('\\', "_"),
        track_no,
        title.replace('\\', "_"),
        i
    );
    ScannedTrack {
        path,
        size_bytes: u64::from(duration_ms) * 176,
        mtime_ms: 1_600_000_000_000 + i as i64,
        title,
        artist,
        album,
        album_artist,
        track_no: Some(track_no),
        disc_no: Some(1),
        year: Some(1970 + (album_idx % 55) as i32),
        genre: "Synthetic".to_owned(),
        duration_ms: Some(duration_ms),
        codec: Some("flac".to_owned()),
        sample_rate_hz: Some(44_100),
        bitrate_kbps: Some(900),
        isrc: None,
        mb_recording_id: None,
        replaygain_track_gain_db: None,
        replaygain_track_peak: None,
        replaygain_album_gain_db: None,
        replaygain_album_peak: None,
        cover_key: None,
        accent_rgb: None,
    }
}
