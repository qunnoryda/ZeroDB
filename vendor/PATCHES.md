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
