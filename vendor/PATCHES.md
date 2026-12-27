# Local Symphonia 0.6.1 Minimal Patch (Symphonia#619)

- **License:** Mozilla Public License 2.0 (`LICENSE` preserved unmodified in each vendored crate directory).
- **Author:** ZeroDB (local `[patch.crates-io]`, no upstream PR / no crate publication).
- **Problem:** `symphonia 0.6.1` defines `MetadataOptions::limit_visual_bytes`, but never propagates it to `FormatReader`s and ignores it in FLAC (`METADATA_BLOCK_PICTURE`) and ISOMP4/M4A (`covr`), retaining large embedded covers in RAM for the entire lifetime of `FormatReader`.

## Modified files (all patch sites marked `PATCHED (ZeroDB, MPL-2.0)`)

1. `symphonia-core/src/formats/mod.rs`
   - Added `FormatOptions::limit_visual_bytes: Limit` (default `Limit::Default`) and builder `.limit_visual_bytes(...)`.
2. `symphonia-core/src/formats/probe.rs`
   - In `Probe::probe`, propagated `meta_opts.limit_visual_bytes` into `fmt_opts.limit_visual_bytes` before instantiating the matched `FormatReader`.
3. `symphonia-core/src/meta.rs`
   - Added `MetadataLog::clear_visuals(&mut self)` to let callers explicitly release retained visuals and shrink buffers if needed.
4. `symphonia-metadata/src/embedded/flac.rs`
   - Added `read_flac_picture_block_limited(reader, limit)` enforcing `Limit::limit_or_default(2 MiB)` BEFORE `read_boxed_slice_exact(data_len)` (`reader.ignore_bytes(...)` on overflow).
   - Kept `read_flac_picture_block` signature compatible (`Limit::None`).
5. `symphonia-bundle-flac/src/demuxer.rs`
   - In `FlacReader::init_with_metadata`, skipped `MetadataBlockType::Picture` in O(1) when `Limit::Maximum(0)` (`block_stream.ignore_bytes(...)`), or invoked `read_flac_picture_block_limited` otherwise.
6. `symphonia-format-isomp4/src/atoms/mod.rs` & `demuxer.rs`
   - Carried `limit_visual_bytes: Limit` on `AtomIterator`, initialized from `FormatOptions::limit_visual_bytes` in `IsoMp4Reader::try_new`.
7. `symphonia-format-isomp4/src/atoms/ilst.rs`
   - Enforced `it.limit_visual_bytes` on `AtomType::CoverTag` (`covr`) BEFORE allocating `MetaTagAtom` (skipped via `AtomIterator::next_header()`), plus payload check in `add_visual_tag`.

## On-demand cover extraction without audio-path retention

- Audio playback opens Symphonia with `MetadataOptions::default().limit_visual_bytes(Limit::Maximum(0))` (zero cover bytes retained during playback).
- To load a cover once for UI/cache (`cover_key` pipeline per D6), either:
  1. Open via `lofty::Probe::open(path)` in a short-lived worker task, extract `Tag::pictures()`, resize/encode thumbnails to disk cache, and immediately drop the `TaggedFile` (recommended per D2); or
  2. Call Symphonia `Probe::probe(..., MetadataOptions::default().limit_visual_bytes(Limit::None))` in a one-shot probe and drop `FormatReader` immediately.

# i-slint-renderer-femtovg 1.19.1: проход посреди кадра (прототип «живого стекла»)

- **License:** как у Slint (GPL-3.0-only OR Royalty-free OR Software), `LICENSES/` сохранены.
- **Зачем:** `set_rendering_notifier` даёт только «до всей сцены» и «после всей сцены»; размыть то,
  что под элементом, и нарисовать поверх сам элемент через публичный API нельзя.
- **Что изменено** (места помечены `PATCHED (ZeroDB)`):
  - `backdrop.rs` (новый): `set_backdrop_hook`, `BackdropRegion`, `BackdropImage`, `BACKDROP_MARKER_WIDTH`;
  - `itemrenderer.rs`: картинка шириной 4093 — это стекло: кадр сбрасывается в GL, приложение отдаёт
    размытую текстуру, femtovg рисует её заливкой (обрезка, скругление, прозрачность — как у всего);
    `State::screen_offset` — где на экране начало координат слоя; слой со стеклом не берётся из кэша
    (запись выбрасывается в начале следующего кадра, `forget_layer_with_backdrop`: раньше — пропадёт слежение за содержимым);
  - `images.rs`: `TextureImporter::flush_mid_frame`, `gl_texture`; `lib.rs`: подключение модуля.
- **Плавность (22.12.2026).** Вызов OpenGL, который возвращает значение (`glGen*`, `glGet*`,
  `glCheckFramebufferStatus`), на NVIDIA останавливает поток окна, пока драйвер не разберёт очередь, —
  0,5–1 мс каждый. Замер: больше половины времени кадра и рывки 40 мс при первом показе экрана.
  - `gl_names.rs` (новый): имена текстур и буферов берутся пачками по 64, проверка буфера кадра — один раз;
  - `images.rs`, `layer_pool`: текстуры слоёв ходят по кругу, размер — с запасом (растущее меню, слой со стеклом);
  - `itemrenderer.rs`, `visit_clip`: скругление маленьких деревьев (обложки, значки) — `clip_path` в шейдере без слоя;
  - `itemrenderer.rs`, `whiten_image`: для `colorize` одна белая копия картинки, цвет — тоном при рисовании;
    раньше каждая смена цвета или прозрачности создавала текстуру;
  - `lib.rs`: `BeforeRendering` не вызывается (лишний сброс команд); `last_frame_parts` — из чего сложился кадр.
- При обновлении Slint — переносить заново.

# i-slint-backend-winit 1.19.1: кадры по обновлению монитора

- **License:** как у Slint, см. выше.
- **Зачем:** штатный таймер кадров считает в целых миллисекундах (360 Гц → 2 мс вместо 2,78), часы анимаций идут
  от каждого события (движения мыши), а `swap_buffers` ждёт VBlank сам — три несогласованных такта.
- **Что изменено** (`PATCHED (ZeroDB)`), только Windows:
  - `frame_throttle/vblank.rs` (новый): поток ждёт VBlank монитора, на котором окно; время анимаций — с ровной сетки
    обновлений; не успеваем — каждое 2-е, 3-е обновление, но ровно (`Pace`); рисовать нечего — поток спит.
    `set_frame_observer`, `set_frame_rate_limit`. Прежний способ для сравнения — `ZERODB_PACING=timer`;
  - `frame_throttle.rs`, `event_loop.rs`, `winitwindowadapter.rs`: подключение; `glcontext.rs`: `SwapInterval::DontWait`;
  - `accesskit.rs`: дерево специальных возможностей обновляется через 250 мс после последнего кадра (не позже 3 с).
    Полная сборка — до 40 мс, и она приходилась на начало каждого перехода.
- При обновлении Slint — переносить заново.
