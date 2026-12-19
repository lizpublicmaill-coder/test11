# OPENFLOW — Resume Guide

## Repository

**GitHub:** https://github.com/Icanter/openflow (private)
Local clone: `D:\Opencode\openflow`

The repo is the source of truth. Every push to `main` triggers a Windows build
(GitHub Actions) producing MSI + NSIS installers. CI now also runs a separate
`Test library crates` job (`cargo test -p openflow-core -p openflow-gpu
-p openflow-ml -p openflow-media --lib`) before the installer job.

## Current State

### ✅ Working
- Rust workspace: `openflow-core`, `openflow-gpu`, `openflow-ml`, `openflow-media`, `src-tauri`
- Tauri 2.0 app builds and produces installers. ffmpeg is gone: HEVC uses
  `libde265.dll` (0.5 MB, built in CI) and H.264 uses OpenH264 statically
  linked into the exe. Both installers stay well under the 25 MB target (final
  numbers in the CI artifact)
- After Effects–style UI: project panel, viewer canvas, transport bar, timeline,
  effect controls, effects & presets panel
- **Project creation modal**: on splash screen, click "New Project" to pick a preset
  (1080p / 4K UHD / Vertical 9:16 / Square 1:1) or custom resolution, select fps
  (24 / 30 / 60 / 120 / 240), set duration — live preview shows dimensions and
  megapixel count; defaults remain 1920×1080 @ 30 fps / 10 s for quick entry via
  keyboard shortcut (coming soon). Backend clamps width ≤ 7680 px, height ≤ 4320,
  fps ≤ 240 (commit `04dbd5a`)
- **Timeline wired to the Rust backend** via Tauri commands:
  - Project: `new_project` (seeds 3 starter layers), `get_project`, `save_project`, `load_project`
  - Layers: `add_layer`, `update_layer`, `delete_layer`
  - Animation: `add_keyframe`, `remove_keyframe`, `evaluate_layer`
  - Effects: `apply_effect`, `toggle_effect`, `remove_effect`
  - Playback: `seek`, `toggle_play`, `set_playing`, `get_timeline`
- UI behavior:
  - Add Layer menu (Video / Image / Text / Shape / Null / Audio)
  - Layer select, hide/show, lock, delete
  - Keyframe diamonds in the properties panel (add at playhead)
  - Editable keyframe rows per property: time, X/Y (or scalar value), easing
    dropdown, and per-property remove
  - Keyframe markers in the timeline (double-click to remove)
  - Drag the timeline ruler (or playhead) to scrub; frame stepping; Space to
    play/pause
  - All 19 easing curves implemented in `openflow-core` (quad, cubic, expo,
    back, elastic, bounce)
  - Effect presets apply/toggle/remove real project effects; each applied
    effect now exposes radius/intensity/amount sliders that persist params
    into the project and drive the software compositor passes
  - Save writes `openflow-project.ofproj` in the working directory

### ✅ Software preview compositor (current)
- `crates/openflow-gpu/src/compositor.rs` renders project state to a real PNG
  frame at any timecode: gradient background, shapes, real text glyphs,
  decoded image/video footage, dashed null/audio bounds
- Layers respect position/scale/rotation/opacity keyframes (via
  `openflow_core::animation::evaluate_keyframe`) and are alpha-composited
- Imported media is sampled bilinearly (rotation included) from the decoder's
  RGBA buffers; video frames come from the cached 640 px preview path or the
  HQ path for export
- Effect passes: Gaussian blur, chromatic aberration, brightness/contrast,
  color balance, levels, noise, sharpen, pixelate, glow, bloom, distort,
  lens flare, curves (editable luma + RGB tone curves, legacy sliders still
  honoured), depth of field (radial focus falloff), tilt shift (sharp band),
  fish eye, and swirl warp
- Warp/fish-eye passes sample bilinearly and clamp to the frame edge, so
  distortion does not leave transparent seams
- **Per-layer effects**: `Layer.effects` holds the same effect presets as the
  project. The Effects panel has a Project / Selected layer target; a layer
  with enabled effects is rendered in isolation on a transparent canvas, the
  existing passes run on that buffer, and the result is alpha-composited back.
  Project-level passes still run last over the whole frame.
- **Multi-select / clipboard**: Ctrl/Cmd+click and Shift+click build a
  selection across the timeline and project panel; the properties panel follows
  the primary layer. Delete/Backspace removes the selection in one undo step,
  Ctrl+C / Ctrl+V and Ctrl+D paste/duplicate with fresh ids at +0.5 s, and
  dragging a selected clip moves the whole selection in one batch.
- **Playback engine** (`feat/playback`): decode-ahead prefetch runs one decode
  at a time behind the playhead (`prefetch_preview`, 30 frames at 640 px,
  re-anchored every 200 ms and cancelled with `frames: 0`), an LRU preview
  cache holds 64 decoded frames, the MF forward-decode window is 30 frames, and
  the viewer renders at 640 px while playing / 960 px paused.
- **Portable projects & relinking** (`feat/relink`): `save_project` writes media
  paths relative to the `.ofproj` when the media lives beside it (in-memory
  paths stay absolute; autosave stays absolute). `load_project` resolves them
  back. A non-blocking banner lists missing media with per-file relink and a
  depth-limited folder search (`missing_media`, `relink_media`,
  `relink_folder`, `choose_media_path`, `choose_folder`).
- **Compositor controls** (`feat/compositor-controls`): all 16 blend modes
  (W3C/PDF separable + non-separable Hue/Saturation/Color/Luminosity),
  Rectangle/Ellipse/Triangle/Star shape types with 2×2 supersampled edges, and
  enforced layer locking across update, trim, keyframes, effects, delete, and
  multi-layer move.
- **Audio mix** (`feat/audio-mix`): timeline waveform peaks per clip
  (`layer_waveform`, 64-entry cache, decodes the speed-scaled source window),
  per-layer Solo (contextual, excludes non-soloed layers), and a master volume
  bus (`Composition.master_volume`) applied in both preview and export.
- **Snapping & ripple** (`feat/snapping`): timeline magnet toggle (persisted in
  `localStorage["openflow.snap"]`), 8 px snapping of clip edges to the playhead,
  timeline bounds, other clip edges, and whole-second ruler marks, with a
  vertical snap guide and timeline edge trim handles. `Shift+Delete` (and a
  toolbar button) ripple-deletes the selection and closes the gap in one undo
  step (`ripple_delete_layers`); locked layers are never deleted or shifted.
- **Text styling** (`feat/text-styling`): `font_family`, `bold`, `italic`,
  `text_align`, `line_height`, `stroke_color/width`, and
  `shadow_color/blur/offset` on `Layer`, rendered by `crates/openflow-gpu/src/text.rs`
  (multi-line, alignment, synthetic bold/italic, outline, blurred shadow, font
  family lookup with safe fallbacks). Unset fields reproduce the previous
  output exactly.
- **Speed / time remapping** (`feat/speed-remap`): `Layer.speed` (0.1–8.0,
  default 1.0) maps timeline time to source time (`source_time_at`,
  `source_span`). Preview, prefetch, export video, audio decode, and the export
  mixer all honor it; audio is resampled (pitch shift expected). The properties
  panel exposes a speed field, presets, and the consumed source range.
- **Per-layer masks** (`feat/masks`): `Layer.mask` holds a rectangle or ellipse
  with a normalised centre/size, rotation, feather (composition pixels),
  opacity and invert. Masked layers always render through the isolation buffer;
  coverage multiplies alpha after effects and before compositing, so preview
  and export match. The properties panel has a compact Mask section. Layers
  without a mask keep byte-identical output.
- **Clip transitions** (`feat/transitions`): `Layer.transitionIn/Out` supports
  `fade`, `dipToBlack`, four directional wipes and `iris`, with per-edge
  duration (0.05 s–min(5 s, clip)) and any `EasingType` curve (linear by
  default). They run in the isolation path after the mask, and timeline clips
  show proportional edge markers.
- **Timeline zoom** (`feat/timeline-zoom`): Ctrl/Cmd+wheel zooms around the
  pointer, plain/Shift wheel scrolls horizontally, `+`/`-` zoom around the
  playhead and `0` fits the composition. One `timeToPx`/`pxToTime` pair drives
  the ruler, clips, playhead, snap guide and keyframe markers; the ruler uses an
  adaptive mm:ss step, playback auto-follows the playhead, and a thin scrollbar
  mirrors the horizontal offset.
- **HEVC export** (`feat/export-hevc`): the export dialog selects H.264 or HEVC
  (H.265) and an optional 1–100 Mbps bitrate (empty keeps the CRF-derived
  rate). HEVC uses the Media Foundation HEVC MFT when the optional Windows
  package is installed and transparently falls back to H.264 otherwise; the
  result reports the codec actually used.
- **Layer grouping** (`feat/grouping`): Ctrl/Cmd+G groups the selected layers and
  Ctrl/Cmd+Shift+G ungroups them. `Layer.groupId` persists in the project;
  plain click/drag on a grouped clip operates on every unlocked sibling, and
  `move_layers` expands groups server-side so the preview and committed move
  agree. Pasted/duplicated layers are remapped to fresh group ids, and grouped
  clips show a small Group badge. Nested groups are out of scope for this v1.
- **Pre-compositions** (`feat/precomp`): `LayerType::Precomp` layers reference a
  `Precomp` stored on the project. The timeline can create a pre-comp from a
  selection, open it for editing (nested, with a parent stack), and merge it
  back into the main composition. Rendering recurses through nested comps with
  a depth/cycle guard; nested audio is flattened onto the main timeline for
  export.
- **Opus, AC-3/E-AC-3 and DTS audio** (`feat/audio-codecs`, `feat/dts-audio`):
  pure-Rust decoders (`opus-decoder`, `filmcraft-ac3`, `oxideav-dts`) extend the
  symphonia path so MKV/MP4 Opus, AC-3/E-AC-3 and MKV DTS tracks decode without
  Media Foundation. Opus handles pre-skip, output gain and mono/stereo
  multistream layouts; AC-3 splits packets into syncframes before decoding; DTS
  Core frames are advanced by the header frame size, the inter-frame QMF tail is
  carried across packets, and the LFE plane is appended at the primary rate with
  the frame's PCMR full-scale scaling.
- **Audio scrubbing** (`feat/audio-scrub`): dragging the playhead plays a short
  (~120 ms) audio burst at the dragged time, throttled to one request per 80 ms.
  The burst stops itself on the audio thread and is skipped during normal
  playback; normal Play clears the burst end so regular playback is never cut
  short.
- **Undo/redo** (`src-tauri/src/history.rs`): every mutating command snapshots
  the project first; rapid edits (slider drags, typing) coalesce into one step.
  Ctrl+Z / Ctrl+Shift+Z / Ctrl+Y and titlebar buttons. 100 steps max.
- **Drag-and-drop import**: Tauri `onDragDropEvent` feeds `import_media_path`,
  which validates extensions and ignores unsupported files. A dashed overlay
  hints where to drop.
- **Autosave/recovery**: the project is written to `autosave.ofproj` in the app
  data dir 2.5 s after it stops changing (temp file + rename). The splash screen
  offers "Restore" with the project name and save time; creating a new project
  clears the recovery file.
- **Open / Save As**: `choose_project_path` wraps a native `.ofproj` dialog for
  both directions. The splash "Open Existing…" button and titlebar buttons
  (📂 / 💾 / 🗂) plus Ctrl+O / Ctrl+S / Ctrl+Shift+S are wired to `load_project`
  and `save_project`.
- Pure-Rust PNG encoder (IHDR/IDAT/IEND + CRC32, flate2 zlib)
- Tauri command `render_frame_command(time_seconds, max_width)` returns a
  `data:image/png` URL; the viewer requests 960 px-wide previews with a
  40 ms trailing throttle, stale-response dropping, and RAF back-pressure
- Type-checked locally via a linker-free scratch harness (no MSVC on the dev
  machine); real build validated by CI (run #37 green, commit `1975929`)

### ✅ Media import & video decode
- Tauri dialog plugin opens a native picker from the project panel `+` button
  or the Add Layer menu (`Import Media…`)
- `openflow-media::probe` reports real dimensions for images and real
  duration/resolution/fps for videos through the native MP4/MOV/MKV demuxers
- `decode_image` decodes PNG/JPEG/WebP/BMP/GIF/TIFF to RGBA8 with a 2048 px
  downscale cap and an mtime-aware 32-entry in-memory cache
- `decode_video_frame` decodes through the Media Foundation SourceReader first
  (one MTA worker, 6-session cache, forward read/seek) and falls back to the
  bundled software decoders — libde265 for HEVC and OpenH264 for H.264; preview
  frames are downscaled to 640 px and 40 frames are cached so scrubbing does
  not re-decode
- Imported media becomes Image/Video layers fitted to the composition; the
  software compositor samples frames bilinearly with rotation support
- Supported containers are MP4/MOV/MKV with H.264 or HEVC; the picker only
  offers those, and everything is decoded in-process (no external executables)

### ✅ Native media pipeline
- `mf.rs`: Media Foundation SourceReader decodes H.264/HEVC MP4/MOV/MKV on a
  dedicated MTA worker with a 6-session cache, forward read/seek and a 30 s
  timeout; RGB32 output is pinned bottom-up (negative stride)
- `mf_encode.rs` + `encoder.rs`: in-process H.264 export through the MF sink
  writer (High profile, bottom-up BGRA); odd dimensions are cropped to even
  instead of falling back to an external encoder; validated by CI run #35
  (commit `0250565`)
- `isobmff.rs`: focused ISO-BMFF demuxer for MP4/MOV covering H.264
  (`avc1`/`avc3`) and HEVC (`hvc1`/`hev1`) with
  stts/ctts/stss/stsc/stsz/stz2/stco/co64 sample tables, raw avcC/hvcC
  parsing, decode-order sample access and keyframe seeking
- `mkv.rs`: Matroska demuxer (EBML, SimpleBlock/BlockGroup, Xiph/EBML/fixed
  lacing, Cues with a cluster-index fallback) exposing codec private data and
  decode-order frames
- `yuv.rs`: planar YUV→RGBA8 conversion with BT.601/BT.709/BT.2020,
  limited/full range, 8/10/12-bit samples and a box-filter downscale that
  converts directly at preview size
- `de265.rs`: libde265 loaded at runtime from `OPENFLOW_LIBDE265`, the exe
  folder or `resources/libde265.dll`; feeds NAL units with presentation
  timestamps so reordered HEVC frames match the requested time; 4 worker
  threads per decoder
- `h264.rs`: OpenH264 0.9 statically linked (BSD-2-Clause, `openh264` crate
  with its bundled Cisco source). The avcC SPS/PPS are fed first, then each
  length-prefixed sample is re-wrapped as Annex B. Because OpenH264 takes no
  timestamp per packet, decoded pictures are matched to the sorted list of fed
  presentation times, which keeps B-frame reordering correct. Conversion reuses
  `yuv.rs` (BT.601 for SD, BT.709 for HD) with a box-filter downscale.
- `native.rs`: software sessions over `isobmff`/`mkv` with keyframe seeking,
  forward decode, a 3-session cache and a 60 s timeout, dispatching to libde265
  or OpenH264 by track codec. Decode order is Media Foundation → bundled
  decoder; metadata probing uses the native demuxers directly
- CI builds libde265 v1.1.3 with a static MSVC runtime and bundles
  `resources/libde265.dll` plus the LGPL license text as Tauri resources;
  OpenH264 is compiled into the exe by Cargo and its BSD license text ships as
  `resources/openh264-LICENSE.txt`
- No external media executable is bundled or downloaded any more: the
  installer carries only `libde265.dll` (0.5 MB) plus the static H.264 decoder

### ✅ Video export / render queue
- `crates/openflow-media/src/encoder.rs`: `VideoEncoder` streams raw RGBA8 into
  the Media Foundation sink writer (H.264 + MP4). Constructor takes
  `(path, width, height, fps, crf, preset)`; `write_frame()` writes one frame;
  `finish()` finalizes and returns the frame count; `abort()` releases the
  writer so the caller can delete the partial file. Drop impl is cancel-safe.
- `decode_video_frame_hq()` in decoder: uncached HQ path up to 2048 px wide,
  reused by the exporter so output resolution is independent of the preview
  cache width
- `render_frame_rgba()` in compositor: new entry returning `RenderedFrame`
  (width, height, rgba Vec<u8>); accepts a `media_width` param so video
  layers decode at full export resolution instead of 640 px preview size
- `render_frame_png()` for single-frame PNG export (existing pipeline,
  wraps `encode_png` on the raw buffer)
- `src-tauri/src/export.rs`: four Tauri commands — `choose_export_path` (save
  dialog for MP4 or PNG), `export_video` (progress events + cancellation),
  `export_frame`, `cancel_export`; progress emitted as `export-progress`
  events with `{frame, total, phase, width, height, output}` payload
- Frontend: Export button (⬇) in Project panel header; modal with output path
  input, quality presets (High quality · Balanced · Smaller file), resolution
  scale slider (0.1–2.0×), animated progress bar, recent-jobs history list,
  Cancel button during render

### ✅ Real text rendering
- `crates/openflow-gpu/src/text.rs` rasterizes real glyphs with the pure-Rust
  `ab_glyph` crate — no system APIs, no bundled font assets
- Font discovery: `OPENFLOW_FONT` env var → bundled `resources/Inter.ttf` →
  Segoe UI / Arial / Tahoma / Verdana → DejaVu Sans; graceful fallback to the
  old placeholder bars when no font is found
- Multi-line centred layout with manual advance + kerning; coverage masks are
  cached (32 entries, keyed by text + pixel size) and tinted per layer color
- Text respects position/scale/rotation/opacity keyframes, composition
  resolution scaling, and export resolution (rasterized at effective size)
- New Text layers seed `Text` / 96 px / white so Add Layer immediately renders
  real text
- Properties panel gains a Text section (content textarea, font size, color)
  with optimistic updates and debounced saves

### ✅ Audio playback
- `crates/openflow-media/src/audio.rs` decodes the first audio track of a
  media file with the pure-Rust `symphonia` crate (AAC, MP3, Vorbis, FLAC, ALAC,
  ADPCM, PCM inside MP4/MOV/MKV plus MP3/WAV/M4A/AAC/FLAC/OGG/MKA files)
- `src-tauri/src/audio.rs` mixes decoded clips on a dedicated `cpal` thread
  (WASAPI on Windows); a `cpal::Stream` is not `Send`, so it never leaves that
  thread and the handle stored in Tauri state is just an `mpsc::Sender`
- Audio layers and the audio track of Video layers are mixed; the mixer wraps
  at composition duration and follows play/pause/seek from the transport
- Import now accepts audio files and creates an Audio layer sized from the
  container's `n_frames`/sample rate
- Decoding is capped at 300 s per file and runs on `spawn_blocking` so the UI
  stays responsive; only the first audio track is used
- **Sync**: the preview clock is anchored to `audio_position` (the output
  device clock). The RAF playhead stays smooth for normal playback; a
  drift-correction poll snaps it back only when it falls more than ~150 ms
  behind, and it is skipped while the mixer is still decoding, when the clock
  is stalled, or right after a loop/scrub.
- **Mixer controls**: `Layer.volume` (0–2 in the UI, clamped 0–4 in the mixer)
  and `Layer.muted`. `audio_gains` updates the live mixer in place, so moving
  the slider does not re-decode clips; export applies the same gain.

### ⏳ Not yet real
- Full-motion playback uses a decode-ahead window plus a 64-frame preview cache
  rather than a streaming ring buffer; RAF back-pressure (commit `945e42b`)
  keeps the queue bounded.
- `openflow-ml` ONNX inference is stubbed
- GPU/wgpu renderer is still a scaffold (software path is used for preview
  and export)
- Alpha-channel effects are approximations; real footage will need the wgpu path

## Build & Run

```cmd
cd D:\Opencode\openflow
npm install
npm run tauri dev      # development
npm run tauri build    # release installers (target/release/bundle/...)
```

Rust stable toolchain is required (`rustup default stable`).

**libde265:** the guaranteed HEVC decoder is `src-tauri/resources/libde265.dll`.
CI builds it automatically. For local dev set `OPENFLOW_LIBDE265` to the DLL
path or place it at `src-tauri/resources/libde265.dll`; without it, HEVC falls
back to Media Foundation (and then reports a decode error).

**OpenH264:** the H.264 fallback is compiled into the exe by Cargo (the
`openh264` crate, `source` feature), so there is no DLL to install or copy and
no environment variable. The first build compiles Cisco's C++ sources, which
adds a few minutes; the crate requires Rust 1.89+ and a C++ toolchain (both
present in CI).

## Next Steps (suggested order)

1. **DTS decode** — the last unsupported common MKV audio codec
2. **Nested groups** — grouping is still single-level (pre-comps now exist)
3. **GPU preview rendering** — port the proven software passes to wgpu/WGSL
4. **ML effects** — convert TFLite models from the APK to ONNX
5. **Code signing** and broader export containers

Done recently: playback decode-ahead/cache, portable projects and relinking,
blend modes/shapes/lock enforcement, waveforms/solo/master bus, timeline
snapping and ripple delete, full text styling, per-layer speed, per-layer
masks, clip transitions, timeline zoom, HEVC export, layer grouping, audio
scrubbing, pre-compositions, Opus/AC-3 decode, and library tests in CI — see
Tasks 9–18 below.

## Architecture Decisions

- **Tauri 2.0** instead of Electron (smaller binary, lower RAM)
- GPU effects via **wgpu/WGSL** compute shaders
- ML effects via **ONNX** models converted from the APK's TFLite files
- UI inspired by After Effects/KeyFlow but with original assets

## IP Note

Do NOT copy KeyFlow's exact layout XMLs, drawables, icons, fonts, or shader source
verbatim. Feature-level inspiration with original implementation is fine.

## Handoff for the next agent (updated 2026-12-09)

### Verified state
- Third feature wave (layer grouping, audio scrubbing) is integrated on
  `integration/wave4`; branch heads `33baf4f` (grouping) and `7b57567`
  (scrubbing) each passed both CI jobs, and the combined tree passes
  `tsc --noEmit` + `vite build` with no merge conflicts.
- Second feature wave (masks, clip transitions, timeline zoom, HEVC export) is
  merged into `main` as `7716347` with branch heads `d943872` (masks), `a6d8258`
  (transitions), `52e922d` (zoom) and `c49299f` (HEVC); each branch was
  dispatched to CI and the integrated tree is validated by main run
  `48234540583`. The only merge conflicts were the adjacent `Layer` fields/tests
  in `types.rs` and the shared isolation path/sections in `compositor.rs` /
  `App.tsx`, all resolved by hand. A follow-up fix (`b04a3dd`) corrected the
  mask toggle state and transition-duration editing.
- Feature wave (playback, relink, compositor controls, audio mix, snapping,
  text styling, speed) is merged into `main` as `e3a44c9`; each branch passed
  `build-windows` + the new `Test library crates` job, and the integrated tree
  is validated by main run `48042763624`.
- Playback is **green**: run `47281402332` (`b0c830b`) passed all steps and
  merged as `f60e153`.
- Relink is **green**: run `47284041593` (`7ccb2b0`, rebased) passed all steps
  and merged as `54092c3`.
- Compositor controls are **green**: run `47287020947` (`4a3c48a`, rebased)
  passed all steps and merged as `4490032`.
- Audio mix is **green**: run `47747228009` (`8a75d41`) passed all steps and
  merged as `8602e4d` (together with the CI test job, run `47749025511`).
- Snapping (`1c54473`), text styling (`ec1cdf4`), and speed (`794c70e`) each
  passed both CI jobs before the integration merge.
- Per-layer effects are **green**: run `47268137307` (`95480ae`) passed all
  steps and merged as `0fa7c42`.
- Multi-select/clipboard is **green**: run `47271387632` (`227824b`, rebased on
  the effects merge) passed all steps and merged as `9853b7b`.
- H.264 fallback is **green**: run `47031433010` (`b1bc13a`) passed all steps.
  The artifact zip grew from 9.06 MB to **9.52 MB** (+0.46 MB) after statically
  linking OpenH264 — installers remain far under the 25 MB budget.
- Open/Save As is **green**: run `47026962070` (`c3520d8`) passed all steps.
- Effect passes are **green**: run `46906298360` (`5bf6b59`) completed with all
  steps successful. That commit added Curves, Depth of Field, Tilt Shift, Fish
  Eye and Warp to `crates/openflow-gpu/src/compositor.rs`.
- Editor basics are **green**: run `46909962773` (`37711f8`) passed all steps.
  That head adds undo/redo, drag-and-drop import, and autosave/recovery on top
  of the effect passes.
- Last confirmed green before that: `beb2144` (run `46579608580`) with audio
  export, source trimming, audio-clock sync, and volume/mute. Merge `5241cf9`
  was green (run `46575631725`, artifact zip 9.06 MB, MSI 5.50 MB, NSIS
  3.78 MB).
- CI is green on both feature branches: `feat/source-trim` run `46572316560`
  (`aeac4be`) and `feat/audio-export` run `46573149874` (`e5ea4e3`).
- Earlier green runs: `46428063145` (`768d2d8`, docs), `46335433161`
  (`9acc8d9`), `46333470501` (`22c2fad`, audio preview), `46331767465`
  (`db0e7fd`), `46219281580` (`eafd304`, ffmpeg-free build).
- Exact installer sizes from the ffmpeg-free artifact (`46219281580`, artifact
  id `15292354974`): `OPENFLOW_0.1.0_x64_en-US.msi` **4.93 MB** and
  `OPENFLOW_0.1.0_x64-setup.exe` **3.38 MB** (zip 8.08 MB). Far under 25 MB.
  The audio-export branch produced a 9.48 MB artifact zip, still well under the
  target.
- Audio preview (symphonia decode + cpal/WASAPI playback, `audio_sync` /
  `audio_play` / `audio_pause` / `audio_seek` / `audio_position`) is merged and
  compiles in CI. `tsc --noEmit` and `vite build` also pass locally.
- **No other feature work is in progress on the remote.** Remote feature
  branches kept on GitHub for history: `feat/playback`, `feat/relink`,
  `feat/compositor-controls`, `feat/audio-mix`, `feat/ci-tests`,
  `feat/snapping`, `feat/text-styling`, `feat/speed-remap`, `feat/masks`,
  `feat/transitions`, `feat/export-hevc`, `feat/timeline-zoom`, `feat/grouping`,
  `feat/audio-scrub` (all merged into `main`), plus the older `feat/source-trim`
  and `feat/audio-export`.
- The repo is cloned at `D:\Opencode\openflow` again (fresh clone on
  2026-12-01); `npm install` has been run.

### Local constraints
- The dev machine has Rust but **no MSVC C++ linker (`link.exe`) and no
  rustfmt**: `cargo check/build/test` cannot run locally for environmental
  reasons. CI is the only Rust validator. Do not spend time trying to fix the
  local toolchain; the user does not want local installs.
- Node tooling works locally: `npm install`, `npx tsc --noEmit`, `npx vite
  build`. Always run these before pushing.
- CI builds libde265 v1.1.3 from source and bundles `libde265.dll` plus its LGPL
  license. Never commit binaries or add an external media executable.
- The OpenH264 dependency compiles C++ in its build script, so `cargo check`
  also needs `cl.exe`; it cannot run on this machine either. CI is still the
  only validator.

### Task 1: audio in exported MP4 — DONE (2026-12-01)
- `crates/openflow-media/src/mix.rs`: offline `MixClip` / `mix_at` /
  `render_block`, mirroring the preview mixer's resampling and channel rules.
- `mf_encode.rs`: `create_with_audio` adds an AAC stream (48 kHz stereo, 16-bit
  PCM input; output type from `MFTranscodeGetAudioOutputAvailableTypes` with a
  hand-built fallback) and `write_audio` stamps contiguous 100-ns sample times.
- `export.rs`: `build_mix_clips` decodes every audible Video/Audio layer from
  its `media_offset` for `duration` seconds; audio is rendered per video frame
  and flushed in 1024-frame chunks. `include_audio` defaults to `true` and any
  audio failure degrades to a valid video-only MP4.
- UI: "Include audio (AAC stereo)" checkbox in the export modal.
- Not yet verified at runtime (CI builds only); no per-layer volume/mute/gain.

### Task 2: source in/out trimming — DONE (2026-12-01)
- `Layer` gained `mediaOffset` / `mediaDuration` (serde-defaulted) plus
  `Layer::source_time_at` and `Layer::clamp_trim` with unit tests.
- The compositor decodes video at `elapsed + media_offset`; preview audio uses
  `decode_audio_file_range` (symphonia accurate seek, pre-roll frames dropped,
  decode-from-zero-and-slice fallback); export audio decodes from the same
  offset.
- `set_layer_trim` clamps the window to the known source length; import records
  it, and the properties panel shows Source In / Source Out / Source Length for
  Video and Audio layers.
- Limits: seek accuracy depends on the container; the 300 s per-file decode
  window still applies.

### Task 3: H.264 software fallback — DONE (2026-12-03)
- `crates/openflow-media/src/h264.rs` wraps OpenH264 0.9.10 through the
  `openh264` crate (BSD-2-Clause, Cisco source compiled by Cargo). It mirrors
  `HevcDecoder` (`push_parameter_sets` / `push_nal` / `decode_pending` /
  `flush` / `reset`), so `native.rs` dispatches by track codec.
- `isobmff`/`mkv` already exposed H.264 samples and `avcC`; MKV's
  `V_MPEG4/ISO/AVC` track now decodes instead of bailing.
- OpenH264 has no per-packet PTS, so the wrapper registers each sample's
  presentation time in a sorted list and assigns the next entry to each
  output picture. That keeps B-frame reordering aligned with the container.
- Colour conversion reuses `yuv.rs`; the matrix is BT.709 for HD and BT.601
  for SD (OpenH264 does not surface the SPS VUI).
- Decode order is unchanged: Media Foundation first, bundled decoder second.
- Licensing note: OpenH264 source is BSD-2-Clause and its license ships as
  `resources/openh264-LICENSE.txt`. The *self-compiled* binary is not covered
  by Cisco's royalty arrangement for their official binaries; this was a
  deliberate choice to avoid a dynamic C shim and keep the build simple.
- Size: static linking added only ~0.5 MB to the artifact zip (9.06 → 9.52 MB);
  installers remain far under the 25 MB budget.

### Task 4: audio/video sync — DONE (2026-12-01)
`audio_position` is now the reference clock. A 500 ms poll compares the mixer
position with the RAF playhead and re-seats the frame only when it drifts more
than `fps * 0.15`; the poll anchors to the first reading and ignores a stalled
clock, so a slow clip decode or a machine without an output device does not
rewind playback. Per-layer `volume` / `muted` were added in the same pass and
feed both the live mixer (`audio_gains`) and export. Not verified on real
hardware yet (CI only builds).

### Task 5: missing effect passes — DONE (2026-12-02)
All five presets that were no-ops now render in the software compositor:
- **Curves**: originally shadows/midtones/highlights lift; now a draggable
  luma/RGB tone curve (monotone cubic, 256-entry LUT per channel).
- **Depth of Field**: radial focus falloff — a blurred copy mixed back by
  distance from `focus_x/focus_y`; sharp inside `range`.
- **Tilt Shift**: same mix, keyed to |y − focus| so a sharp band stays in focus.
- **Fish Eye**: barrel/pincushion radial distortion (bilinear, edges clamped).
- **Warp**: swirl inside `radius`, strongest at the centre.
Params are exposed in the effects panel through `EFFECT_PARAMS`; defaults match
the compositor fallbacks, so newly applied effects are visible immediately.

### Task 6: editor basics — DONE (2026-12-02)
- **Undo/redo**: `src-tauri/src/history.rs` keeps up to 100 project snapshots.
  Every mutating command calls `record_history` before changing the project;
  edits less than 700 ms apart coalesce so a slider drag is one undo step.
  Exposed as the `undo` / `redo` commands, titlebar buttons, and Ctrl+Z /
  Ctrl+Shift+Z / Ctrl+Y. Creating or loading a project clears the stacks.
- **Drag-and-drop import**: `import_media_path(paths)` validates extensions,
  skips non-media files, and reuses `layer_from_path` (extracted from
  `import_media`). The frontend listens to Tauri's `onDragDropEvent` and shows
  a dashed "Drop to import" overlay on enter/over.
- **Autosave/recovery**: `autosave` writes `autosave.ofproj` under the app data
  dir (temp file + rename) 2.5 s after the project stops changing. The splash
  screen calls `autosave_info` and offers a "Restore …" button; `createProject`
  clears the recovery file so a new project does not inherit it.
- **Open / Save As**: `choose_project_path(kind: "open" | "save")` opens a
  native `.ofproj` dialog. The splash "Open Existing…" button, titlebar buttons
  and Ctrl+O / Ctrl+S / Ctrl+Shift+S call `load_project` / `save_project`.

### Task 7: per-layer effects — DONE (2026-12-04)
- `Layer.effects` (`Vec<ActiveEffect>`, serde-defaulted) stores per-layer
  presets. New commands `apply_layer_effect`, `set_layer_effect_param`,
  `toggle_layer_effect` and `remove_layer_effect` mirror the project-effect
  commands and snapshot history once per mutation.
- `render_frame_rgba` draws a layer with enabled effects into a transparent
  full-canvas buffer, runs the existing passes on it, then alpha-composites it
  back; layers without effects keep the direct-draw fast path. Project passes
  still run last over the whole frame.
- The Effects panel gained a Project / Selected layer target. It falls back to
  Project when nothing is selected, and effect mutations invalidate the preview
  cache.
- Caveat: blur/pixelate average straight alpha, so semi-transparent edges can
  fringe; glow/bloom/flare cannot extend beyond the layer's alpha.

### Task 8: multi-select and clipboard — DONE (2026-12-04)
- Selection is `selectedLayerIds` + `primaryLayerId`; Ctrl/Cmd+click toggles,
  Shift+click range-selects, empty timeline space clears. Properties, keyframes,
  trim and volume/mute follow the primary layer.
- `delete_layers(ids)` deletes the selection in one history step; `insert_layers`
  regenerates ids and offsets +0.5 s (paste and Ctrl+D duplicate);
  `move_layers(ids, delta)` moves the selection on drag release, clamped so the
  earliest clip stays at or after zero.
- The clipboard is frontend state holding full `Layer` JSON, so keyframes,
  effects, trim and audio fields survive copy/paste.
- Grouping and pre-comps were not yet available at this point; see Tasks 15
  and 17.

### Task 9: playback engine — DONE (2026-12-07)
- `prefetch_preview(time_seconds, fps, frames, max_width)` warms a decode-ahead
  window one decode at a time (max 120 frames), `frames: 0` cancels an in-flight
  pass; the frontend requests 30 frames at 640 px, throttled to 200 ms and
  re-anchored as the playhead moves.
- `openflow-media` keeps a 64-entry LRU preview cache (`clear_preview_cache` on
  project reset/load/restore) and the MF SourceReader forward window grew from 8
  to 30 frames.
- The viewer renders at 640 px while playing and 960 px paused, and prunes the
  frontend frame cache by distance from the playhead.

### Task 10: portable projects and relinking — DONE (2026-12-07)
- `save_project` relativizes media paths that live under the project directory
  (forward slashes, case-insensitive Windows comparison); the in-memory project
  and autosave stay absolute. `load_project` resolves relative paths against the
  `.ofproj` parent.
- New commands: `missing_media`, `relink_media`, `relink_folder` (depth 4,
  case-insensitive filename match, one undo step), `choose_media_path`,
  `choose_folder`. The UI shows a non-blocking banner plus per-layer warning
  badges and dimmed names.

### Task 11: compositor controls — DONE (2026-12-07)
- 16 blend modes implemented with W3C/PDF math (separable: Multiply, Screen,
  Overlay, Darken, Lighten, ColorDodge, ColorBurn, HardLight, SoftLight,
  Difference, Exclusion; non-separable: Hue, Saturation, Color, Luminosity).
  `Normal` with no effects keeps the original direct-draw path.
- Shapes: Rectangle (byte-identical legacy path), Ellipse, Triangle, and a
  5-point Star with 2×2 supersampled anti-aliasing.
- Lock is enforced on update/trim/keyframes/effects/delete/move; locked layers
  survive `delete_layers` and are excluded from `move_layers` deltas.

### Task 12: audio mix — DONE (2026-12-07)
- `layer_waveform(layer_id, buckets)` returns per-bucket peak amplitudes from a
  64-entry cache; peaks decode the speed-scaled source window and draw inside
  clip bars (symmetric `waveformPath` in a 100×100 viewBox).
- `Layer.solo` (contextual: any audible solo excludes non-soloed layers) and
  `Composition.master_volume` (0–4, default 1.0) applied by preview gains and
  the export mixer (`set_master_volume`).

### Task 13: editing polish — DONE (2026-12-08)
- Snapping (`localStorage["openflow.snap"]`, 8 px): clip drag and trim edges snap
  to playhead/timeline bounds/clip edges/whole seconds, with a snap guide;
  multi-select drag uses one offset. Timeline trim handles added.
- Ripple delete (`Shift+Delete`, toolbar button) closes the deleted span in one
  history step without touching locked layers (`ripple_delete_layers`).
- Text styling fields and renderer (multi-line, alignment, bold/italic, stroke,
  shadow, family fallback) with byte-identical output when unset.
- `Layer.speed` 0.1–8.0 with `source_time_at`/`source_span` mapping across
  preview, prefetch, export video, audio decode, and export mix; trim handles,
  waveform peaks, and the properties Speed panel are speed-aware.
- CI runs `cargo test` for the pure library crates in a separate job.

### Task 14: masks, transitions, export codec, timeline zoom — DONE (2026-12-09)
- Masks (`feat/masks`, `d943872`): rectangle/ellipse with feather, opacity,
  rotation and invert; evaluated in output-pixel space after effects so preview
  and export clip identically.
- Clip transitions (`feat/transitions`, `a6d8258`): fade, dip-to-black, wipe
  left/right/up/down and iris, each with duration and easing; identity when the
  fields are absent.
- Timeline zoom (`feat/timeline-zoom`, `52e922d`): 1–20× zoom anchored at the
  pointer, wheel scrolling, `+`/`-`/`0` shortcuts, adaptive mm:ss ruler,
  scrollbar and playhead auto-follow; drag/trim/snap math converted to px.
- HEVC export (`feat/export-hevc`, `c49299f`): H.264/HEVC selection plus
  1–100 Mbps bitrate; probes the MF encoder catalogue and falls back to H.264
  with a user-facing note when the OS HEVC package is missing.
- Merge fixes: mask and transition share the isolation path in the order
  effects → mask → transition → blend; a duplicate `smoothstep` helper was
  renamed; the transitions properties panel, timeline markers and export-modal
  codec/bitrate controls were completed; all timeline geometry now uses the
  px coordinate helpers.

### Task 15: layer grouping — DONE (2026-12-09)
- `Layer.groupId` (optional, serde-compatible with old projects) plus
  `group_layers` / `ungroup_layers`, each one history step.
- `move_layers` expands the request to every unlocked sibling, so direct command
  callers cannot move half a group; the frontend expands the same ids for the
  drag preview.
- Plain click/drag on a grouped clip selects/moves the whole group; Ctrl/Cmd+G
  groups, Ctrl/Cmd+Shift+G ungroups, toolbar buttons and clip badges included.
- Paste/duplicate remaps each source group to a fresh id so copies stay
  independent. Nested groups remain out of scope; pre-comps were added later
(Task 17).

### Task 16: audio scrubbing — DONE (2026-12-09)
- `audio_scrub(time)` starts a ~120 ms burst at the dragged playhead time; the
  audio thread stops it on its own (`scrub_end`) instead of leaving playback
  running. Normal Play/Pause clear the burst marker.
- Frontend throttles requests to one per 80 ms, skips them during normal
  playback, and fires them without awaiting so ruler drags stay responsive.

### Task 17: pre-compositions — DONE (2026-12-11)
- `LayerType::Precomp` layers carry `precomp_id`; each composition keeps its
  layers in `Project.precomps`, so serialized projects stay self-contained and
  old projects load unchanged (the new fields are optional/defaulted).
- `create_precomp`, `open_precomp` (frontend stack) and `explode_precomp`:
  creating lifts the selection into a new pre-comp and replaces it with one
  pre-comp layer; exploding copies the nested layers back with fresh ids,
  remapped group ids, and centred/scaled geometry.
- The compositor recurses through `render_comp_frame_rgba` with
  `MAX_PRECOMP_DEPTH = 8` and a UUID stack that stops cycles; nested layer
  effects, masks and blend modes render at the pre-comp's resolution.
- Audio under pre-comp layers is flattened recursively onto the main timeline
  for export; the export command always renders the main composition.
- Editor: create/open/back/explode buttons, a pre-comp list in the project
  panel, double-click to enter, and a breadcrumb showing the parent stack.

### Task 18: Opus and AC-3/E-AC-3 audio — DONE (2026-12-11)
- Symphonia 0.5.5 maps `A_OPUS` to `CODEC_TYPE_OPUS` but ships no decoder, and
  maps `A_AC3`/`A_EAC3` to `CODEC_TYPE_NULL`; both are handled by pure-Rust
  fallbacks bundled into `openflow-media` (`opus-decoder 0.1.1`,
  `filmcraft-ac3 0.9.0`), so no Media Foundation or external DLL is required.
- Opus parses `OpusHead` (channels, pre-skip, output gain, mapping family),
  supports mono/stereo multistream, and drops the codec delay samples.
- AC-3/E-AC-3 parse one syncframe at a time with `parse_header`, advance by
  `header.frame_bytes`, and decode each frame separately (decoder state carries
  overlap across frames).
- Duration/time-base handling uses `TimeBase` ticks (`frames_to_seconds`)
  instead of assuming sample frames; seeking primes the decoder and drops
  packets before the in point.

### Task 19: project workbench on the splash screen — DONE (2026-12-11)
- The splash is now a two-column layout: hero/actions on the left, a "Your
  workbench" panel on the right listing saved projects.
- `src-tauri/src/recent.rs` owns a small `recent-projects.json` index in the app
  data directory (max 12 entries, newest first). `save_project` and
  `load_project` record the project automatically.
- Each row shows its index, the project name, resolution/FPS/aspect ratio and a
  thumbnail rendered by `render_comp_frame_scaled` at 480 px and cached as a PNG
  data URL. Thumbnails are generated on worker threads / `spawn_blocking`, so
  the list appears instantly and fills in progressively.
- Names are editable inline (pencil button or double-click; Enter/blur commit,
  Escape cancels) and the rename is written back into the `.ofproj` as well as
  the index. Clicking a row loads the project and clears stale autosave data.
- On first launch an `OPENFLOW Demo.ofproj` is seeded into the app data folder so
  the workbench is never empty; entries whose file disappeared are dropped.
- `new_project` now builds through the shared `starter_project` helper, so the
  demo and fresh projects look identical.

### Task 20: workbench actions, File menu, export settings, cheaper CI — DONE (2026-12-11)
- Workbench rows gained reveal (`explorer /select` via a `reveal_project` command)
  and remove (`remove_recent_project`, index-only; the `.ofproj` stays on disk)
  actions; remove is confirm-gated.
- The demo project is now seeded only when the index file is absent, so removing
  the last entry no longer resurrects it.
- Opening a project refreshes its workbench thumbnail (`record_saved`) instead of
  reusing a stale one.
- The editor's File menu is a real dropdown: New Project, Open Existing, Save,
  Save As, plus the five most recent projects (loaded through the same flow as
  the splash rows).
- Dropping files on the window partitions `.ofproj` files from media: on the
  splash a project opens directly, with a drop overlay; with a project already
  open the drop is refused with a status message so unsaved work cannot be
  replaced silently. Media still imports as before.
- Export dialog: scale/quality/audio now persist alongside codec/bitrate, a
  "Reset to defaults" action clears all five keys, an estimated output size is
  shown when an explicit bitrate is set, and Escape closes the dialog unless an
  export is running.
- CI: `workflow_dispatch` takes a `bundle` input; integration runs can build with
  `--no-bundle` and skip artifact upload, and the libde265 cmake build is cached.
  A full bundled run is reserved for `main`.

### Task 21: close project, project settings, first-save flow — DONE (2026-12-11)
Merged on `integration/base3` and validated by CI run 48907216525 (`feab914`).
- Rust: `update_composition` (name/width/height/fps/duration with the same
  clamps as `new_project`; clears undo history and the preview cache, never
  touches layer timing, geometry or media offsets) and `close_project` (drops
  the project, timeline, history, preview cache, waveform cache and the
  recovery autosave file).
- Close Project lives in the File menu; dirty projects ask for confirmation
  before closing, and New Project asks before discarding edits.
- The first Save of a project that has never been written opens the save
  dialog; later saves go straight to the known path, and Save As reassigns it.
  The titlebar shows an amber dot while there are unsaved changes and the
  project name tooltip is the current file path.
- Composition panel header (gear) and File → Project Settings… open a settings
  modal for name, resolution, fps and duration, with inline validation and a
  note that existing layers are not rescaled or retimed. The entry points are
  disabled while a pre-comp is active.
- Opening another project (dialog, File-menu recent or workbench) asks before
  discarding unsaved edits.

### Task 22: base completion — draft preview, DTS, app-crate tests (2026-12-12)
- **Draft preview** (`feat/draft-preview`, merged): a Draft toggle in the viewer
  toolbar halves preview rendering (640→320 px while playing, 960→480 px paused)
  for smoother playback on heavy compositions. Cached frames are keyed by quality
  (`f`/`d` prefix) so toggling never shows a stale resolution, and the setting
  persists in `localStorage["openflow-draft-preview"]`.
- **DTS audio** (`feat/dts-audio`, merged): `oxideav-dts` (pure Rust, no FFI, no
  build script) decodes DTS Core from MKV. Detection uses the `7FFE8001` sync
  (byte-swapped variant included); packets advance by the header frame size, a
  bad frame is skipped, and 16 consecutive errors abort the decode. The stream
  decoder carries the QMF filter tail and its LFE plane is interleaved with the
  primary channels.
- **Playhead/window-close fixes** (`390bba7`): `applyProject` clamps the playhead
  to the on-screen composition after any project swap (settings, undo, pre-comp
  changes), and the Tauri window-close event asks before quitting with unsaved
  work. Editor shortcuts are suppressed while a modal or the File menu is open.
- **Settings playhead time** (`6865090`): changing the composition fps rescales
  the playhead frame index so it keeps the same timecode instead of jumping.
- **Frameless window chrome**: the custom titlebar is a Tauri drag region and now
  has minimize / maximize / close buttons; close goes through the same
  unsaved-work guard. `src-tauri/capabilities/default.json` grants `core:default`
  plus `allow-close`, `allow-destroy`, `allow-minimize`,
  `allow-toggle-maximize` and `allow-start-dragging`. `allow-destroy` is
  mandatory: `onCloseRequested` finishes a confirmed close by calling the JS
  `destroy()` command, which `core:window:default` does not include.
- **App-crate CI tests** (`feat/app-tests`, merged as `12977fd`): the workbench
  index in `src-tauri/src/recent.rs` is split into pure, path-based functions
  (`read_index_file`/`write_index_file`/`upsert`/`remove_entry`/`normalize`)
  so it can be unit-tested without a Tauri runtime. A new `src-tauri/src/lib.rs`
  exposes `pub mod recent;` and `main.rs` now reaches it as `openflow_app::recent`
  (a `pub(crate) use recent::starter_project;` and
  `pub(crate) use recent::read_project_file;` re-export keeps command call sites
  unchanged; both functions are `pub` in the lib because a `pub(crate)` item is
  not importable from the separate binary crate). Tests cover normalize
  case/slashes, upsert ordering/refresh/cap at `MAX_RECENTS = 12`/thumbnail
  preservation, remove by normalized path, and a write/read round-trip in a
  unique per-test temp dir (plus missing/corrupt-index behavior). `upsert` now
  sorts newest-first before truncating so the cap always drops the least
  recently used entry. CI's `test` job now also runs `npm install` +
  `npm run build`, writes placeholder bundle resources (tauri-build validates
  `bundle.resources` but the real `libde265.dll` is only built in
  `build-windows`), and runs `cargo test -p openflow-app --lib` (timeout raised
  to 20); `build-windows` is unchanged.
- **CI follow-up (local only, not re-run)**: run `48930453966` failed because
  `recent.rs` still carried dead copies of the portable-path helpers without the
  `Component` import (E0425/E0433) and `record_and_thumb` returned a reference to
  a temporary (E0515). Those helpers were removed from `recent.rs` (main.rs
  keeps its own), the thumbnail check now clones, and the `test` job gained the
  placeholder-resource step. GitHub Actions minutes were nearly exhausted, so
  these fixes are committed but the workflow has not been re-dispatched.

### Other known gaps
- The workbench can import a folder and rescan on demand, and removal is
  undoable, but there is still no filesystem watch: new projects appear only
  after **Refresh** or the next save/open.
- DTS support is DTS Core only: 14-bit packed sync words and the DTS-HD/XLL
  extensions are ignored (a Core stream inside DTS-HD still decodes).
- Preview decode is still per requested frame (decode-ahead + LRU cache, no
  streaming ring buffer).
- Still missing: nested groups and snapping in the project panel. Pre-comps are
  single-parent (a pre-comp can be used by many layers, but editing always
  targets the active comp).
- Grouping is single-level: Ctrl/Cmd+click toggles only the clicked layer, and
  locked siblings are excluded from group move/select.
- Pre-comp nested audio is flattened for export and preview mixing; per-comp
  volume keyframes on the pre-comp layer itself apply, but audio inside a
  pre-comp cannot be soloed independently of the main timeline.
- Scrub bursts ramp in/out over 4 ms and playhead jumps crossfade from the last
  output sample, so scrubbing and looping no longer click. The burst stop can
  still overshoot by one output buffer, but the tail is enveloped to silence.
- HEVC export depends on the optional Windows HEVC Video Extensions package;
  without it exports fall back to H.264 (reported in the export dialog).
- Duplicate effects share keyframe curves because param targets are still
  keyed by case name (`effect:<effect_id>:<param>`); per-instance animation
  needs a target-format migration. Applying an effect from the browser still
  no-ops when that effect name is already in the stack; use the ⧉ button on a
  stack entry to add a second copy.
- LUT effect paths are stored as absolute filesystem paths (not bundled by
  portable projects). Subtitle import supports `.srt` only and always targets
  the main composition.
- Project-panel snapping (the project panel still has no drag reordering) and
  nested groups remain unimplemented.
- Clip transitions are per-clip edge effects, not linked cross-clip dissolves
  between overlapping clips.
- Per-layer effects run on a bounded crop of the layer's alpha; depth-of-field
  remains a radial approximation, and the crop is anchored to the layer, so
  pattern passes are no longer frame-aligned.
- `openflow-ml` ONNX inference and the wgpu renderer are scaffolds.
- No code signing; `cargo test` covers library crates plus the app crate's
  workbench index (`openflow-app --lib`), but not the Tauri binary's remaining
  modules (`audio`, `export`, `history` are private to `main.rs`).

### Build, push and CI recipe
Pushing `main` triggers CI automatically. Pushing a feature branch does **not**
(the workflow triggers on push to `main` and PRs to `main`), so dispatch the
workflow for the branch or open a PR. Use a PAT in `$env:GH_TOKEN` with repo and
actions scopes; never commit the token.

```powershell
$h = @{
  'User-Agent' = 'openflow'
  'Authorization' = "Bearer $env:GH_TOKEN"
}
# clone if needed
git clone https://github.com/Icanter/openflow.git D:\Opencode\openflow
cd D:\Opencode\openflow
git checkout -b feat/my-change
# ... edit, then validate the frontend ...
npx tsc --noEmit
git add -A
git -c user.name="openflow" -c user.email="openflow@local" commit -m "feat: my change"
git -c credential.helper= push "https://x-access-token:$env:GH_TOKEN@github.com/Icanter/openflow.git" HEAD:refs/heads/feat/my-change
Invoke-RestMethod -Method Post `
  -Uri 'https://api.github.com/repos/Icanter/openflow/actions/workflows/build.yml/dispatches' `
  -Headers $h -ContentType 'application/json' -Body '{"ref":"feat/my-change"}'
# integration-only check (no MSI/NSIS, no artifact upload):
#   -Body '{"ref":"integration/wave7","inputs":{"bundle":"false"}}'
# poll: GET /actions/runs?branch=feat/my-change&per_page=1
# logs: GET /actions/runs/<run_id>/jobs then GET /actions/jobs/<job_id>/logs
```
If dispatch returns 403/404, open a PR instead (`head: feat/my-change`,
`base: main`); subsequent pushes to that branch then trigger CI. Builds take
15-25 minutes with bundling, ~10-14 without. Artifact download from GitHub can be
slow in this environment; allow ~25 minutes or read sizes from the API/`curl.exe`
with a long timeout. The private repo has a monthly Actions minute quota: run CI
once per integration branch, not per feature branch, and keep `main` pushes
green.

## P0 editor pass (local branch `integration/p0`, not pushed)

Base: `1e08501` (local `integration/base3`). Six reviewed P0 gaps were
implemented in parallel worktrees and merged into one local branch. Nothing was
pushed and CI was not dispatched (Actions quota); GitHub `integration/base3`
remains at `2c0738a`.

### 1. Split / razor + linked A/V
- `Layer.link_group` (`#[serde(default)]`) identifies linked A/V partners.
- Pure `Layer::split_at(time)` in `openflow-core` splits Video/Audio/Image/
  Text/Shape at a timeline time: left half keeps the id, right half gets a new
  UUID, media halves advance `media_offset` by `local * speed`, effects/mask/
  transitions/groups/links are copied, and animation keyframes (including the
  generic param map) are rebased by the cut.
- Commands: `split_layer` (splits the whole link group in one history step),
  `link_layers`, `unlink_layers`. `move_layers`/`set_layer_trim` mirror
  linked partners.
- UI: toolbar **Split** button, `S` shortcut (playhead under the topmost layer
  when nothing is selected), **Link/Unlink** toggle and a `Link` clip badge.

### 2. Preview pipeline (GPU path still optional)
- `crates/openflow-gpu/src/preview_cache.rs`: bounded LRU keyed by
  (path, media offset, width, source frame) with entry + byte budgets, playback
  window trimming, hit/miss stats and tests. Wired through
  `decode_preview_video_frame`; the CPU compositor remains the default and the
  fallback.
- Full wgpu compositing is **not** implemented; the existing `renderer.rs` is
  still a scaffold. The win here is memory-bounded decode-ahead caching.

### 3. Generic keyframes
- `LayerAnimation.params: HashMap<String, Vec<Keyframe<f64>>>` with targets
  `volume`, `effect:<id>:<param>` and `layerEffect:<id>:<param>`.
- `sample_param` in core; `add/remove/update_keyframe` accept any valid
  target; new `evaluate_layer_params` command; compositor/export/preview mix
  sample `volume` and effect parameters where present.
- UI: diamond toggles next to the volume slider and every effect parameter
  slider; param keys are included in timeline keyframe markers and the
  double-click remove path. Bezier/curve editing is still not implemented.

### 4. Export depth
- `export_video` gained `range_start`/`range_end`, `fps_override` and
  `audio_only`. Range is clamped to the composition; audio-only writes a
  48 kHz stereo 16-bit PCM WAV (`wav_header`/`wav_data_len` tested) and
  bypasses video entirely. Frame stepping and audio chunk math use the range.
- UI: audio-only checkbox (extension switches to `.wav`), frame-rate select
  (Project/24/25/30/50/60/custom, persisted), in/out range inputs + Clear,
  `I`/`O` shortcuts and a shaded range band on the ruler.
- HEVC still falls back to H.264 when the Windows extension is missing.

### 5. Audio editing
- `Layer.fade_in`, `fade_out`, `pan` (all `#[serde(default)]`),
  `effective_gain_at` and `pan_gains` (linear balance).
- Preview mixer and export mixer both apply fades per sample and pan; scrub
  bursts get a 4 ms in/out ramp, and >2-channel sources are downmixed with a
  documented FL/FR/FC/LFE/surround matrix.
- `audio_params` updates gain/fades/pan live without re-decoding. UI exposes
  Fade In, Fade Out and Pan for Video/Audio layers.

### 6. Transitions + trim tools
- `dissolve_partner`/`cross_dissolve_coverage` make a `fade` edge on an
  upper visual clip dissolve over an overlapping lower clip instead of dipping
  to black (only fades; wipes/iris keep edge behaviour).
- Commands `ripple_trim` and `roll_trim` (same-class neighbour rule, one
  frame minimum, one history step). UI: Alt+drag trim handles ripple,
  Shift+Alt+drag rolls the shared boundary.

### Post-merge compile audit
Because Rust cannot be compiled here, the merged diff was re-read as a manual
type/borrow check. Verified:

- Every `LayerAnimation { .. }` literal is the two in `Layer::split_at` and both
  include `params`; `LayerAnimation` derives `Default`. `Layer::new` sets all new
  fields (`link_group`, `fade_in`, `fade_out`, `pan`).
- All four `MixClip` literals and the audio `Clip` literal include `volume_keys`;
  label shorthand `..tone_clip(..)` covers the rest.
- `remove_keyframe`/`update_keyframe` generic arms borrow `params` correctly
  (the empty check ends the `get_mut` borrow before `remove`).
- New `apply_effect_pass_for_layer`/`_for_comp` wrappers match the shared
  `apply_effect_pass_with` dispatch; every call site passes the 6/6/6-argument
  shape, and `apply_transitions` passes the two dissolve flags.
- `render_frame_rgba`/`render_comp_frame_rgba` gained `media_width`; all eight
  call sites (export, PNG, RGBA, tests) use the new arity.
- Every frontend `invoke` target added by this pass is registered in
  `generate_handler!` (`split_layer`, `link_layers`, `unlink_layers`,
  `ripple_trim`, `roll_trim`, `evaluate_layer_params`, `audio::audio_params`,
  `export::export_video`).
- Preview cache API used by the compositor/prefetch (`decode_preview_video_frame`,
  `frame_index_for`, `trim_windows`, `clear`) exists and is re-exported from
  `openflow-gpu`; `decode_video_frame_uncached` is exported from `openflow-media`.

Fixed during the audit: `audio_params` now also accepts `volumeKeys`, so
animated volume curves reach the running mixer without a re-decode (previously
only a fresh `audio_sync` applied them).

### Follow-up fixes (post-audit)
- **Pre-comp audio in preview.** `buildAudioClips` only walked the active
  composition's own layer list, so audio inside a nested pre-comp was silent in
  playback while export (which flattens pre-comps) played it. `App.tsx` now
  flattens the active composition through `flattenAudioLayers`, mirroring
  `flatten_audio_layers` in `export.rs` (same offset/time-scale/gain math,
  depth cap, clip clamped to the enclosing pre-comp's out point). Clip duration
  and speed are expressed in the active composition's time base, so nested
  layers decode the same source window as export.
- **Frame export respects the open pre-comp.** `export_frame` always rendered
  the main composition, so saving a still while a pre-comp was open captured the
  wrong picture. It now takes an optional `comp_id` and uses the new
  `render_comp_frame_png`; the UI passes `activeCompId`.

### Editing pass: animated values, marker drag, loop, meters, pre-comp export
- **Layer-local keyframe clock.** `evaluate_layer`/`evaluate_layer_params` now
  subtract `Layer.start_time` before sampling, matching what the compositor does
  with `elapsed` and what `Layer::split_at` rebases. Keyframe editing commands
  (`add_keyframe`, `toggleParamKeyframe`, `remove/update_keyframe`) and marker
  placement all convert the playhead with `localTimeFor`, so a clip that starts
  at 5 s shows its keys at 5 s + t while still sampling the right value.
- **Inspector shows evaluated values.** Volume and effect-param sliders read the
  sampled value at the playhead (diamond on the label marks an animated param).
  Dragging an animated slider stages the value in `paramDraft` and writes one
  keyframe on pointer-up/blur (`commitStagedParam`), so a drag is a single undo
  step; static params still update live. Animated effect sliders skip the live
  `setEffectParam` call for the same reason.
- **Draggable keyframes.** `move_keyframes`/`move_keyframes_in` move a whole
  time column (all params sharing one local time) in one history step. Markers
  drag with a frame-snapped preview (`kfDrag`, `.kf-marker.dragging` via window
  pointer listeners, ESC/cancel restores). `,`/`.` jump to the previous/next
  keyframe of the selected layer.
- **Loop playback.** Transport Loop button (`IconLoop`, `L` shortcut) wraps the
  RAF clock inside the In/Out range, re-issuing `audio_seek` and `seek` so audio
  and picture restart together. Falls back to clear playback when In >= Out.
- **Output level meters.** The mixer stores the peak abs sample per channel in
  every `fill` block; `audio::audio_levels` returns the latest pair and the
  transport shows a two-bar meter polled a few times a second.
- **Export the open pre-comp.** `export_video` takes an optional `comp_id`
  (validated against `project.precomp`), resolves duration and frame size from
  that pre-comp, renders through `render_comp_frame_rgba`, and builds the mix
  from its flattened layers with `build_mix_clips_for`. The export dialog shows
  an "Export open pre-comp" checkbox whenever a pre-comp is active.
- **Keyframes work inside pre-comps.** `add_keyframe`, `remove_keyframe`,
  `update_keyframe`, `move_keyframes` and `evaluate_layer` used
  `Project::layer`/`layer_mut`, which only search the main composition; they now
  use `layer_any`/`layer_mut_any` like the rest of the layer commands, so the
  inspector and the markers behave the same in an open pre-comp.
- **Z-order reorder.** `move_layer_order` swaps a layer with its neighbour in
  the same composition list (history-safe, clamps at the edges). UI: Order ▲/▼
  buttons in the Layer section plus `Ctrl+]`/`Ctrl+[`.

### Editing polish batch (2026-12-14)
- **Workbench folders.** `discover_ofproj` walks a picked folder three levels
  deep (hidden dirs skipped, 48 files max) and `import_recent_folder` records
  every readable `.ofproj` it finds. The splash gained **Add folder** and
  **Refresh** buttons, and **Remove from workbench** now leaves an undo strip:
  `restore_recent_project` re-reads the file and rebuilds the entry. Watch mode
  is still not implemented; a rescan is manual.
- **WAV export layout.** Audio-only exports accept `audio_rate` (44.1/48/96 kHz)
  and `audio_bits` (16/24) through `export_video`; the dialog persists both. The
  muxed MP4 track stays 48 kHz AAC because that is what the encoder accepts.
  `pcm_sample` packs 24-bit little-endian and clamps the extremes so the peak
  cannot wrap to negative.
- **Layer effects are bounded.** `apply_layer_effects` measures the alpha
  bounding box of the layer's isolated buffer; below two thirds of the frame it
  runs the effect stack on a cropped copy with a 96 px margin and pastes the
  result back. Big blur stacks on small clips stop scanning millions of
  transparent pixels, and pattern/centre-anchored passes (pixelate, swirl) now
  follow the layer instead of the frame origin.
- **Click-free playhead jumps.** The mixer keeps the last sample pair and
  crossfades out of it for `SCRUB_RAMP_SECONDS` whenever the playhead jumps
  (`Scrub`, `Seek` — including loop wraps — and `Play`). Scrub bursts already
  had a 4 ms rise/fall; this covers the case where a jump interrupts real
  playback mid-waveform.
- Tests: `discover_finds_projects_in_subfolders_and_ignores_other_files`,
  `discover_skips_hidden_folders_and_honours_the_limit`,
  `wav_rate_and_depth_are_clamped_to_supported_values`,
  `pcm_sample_packs_little_endian_at_the_requested_depth`,
  `alpha_bounds_reports_the_visible_rectangle`,
  `layer_effects_leave_a_transparent_buffer_untouched`.

### Tone curve editor (2026-12-14)
- **Editor.** `CurveEffectEditor` replaces the three "Curves" sliders with a
  draggable SVG curve: RGB master plus R/G/B tabs, double-click to add a point,
  double-click a point to remove it, drag to reshape, and Linear/S-Curve/
  Bright/Faded presets. Endpoints stay on x = 0/1 but move vertically.
- **Storage.** Curves are text parameters on the effect: `curve` (master) and
  `curve_r` / `curve_g` / `curve_b`, formatted `"x,y;x,y;..."`. Two new
  commands write them (`set_effect_text_param`, `set_layer_effect_text_param`,
  capped at 4 KB); they record history like the numeric setters, and drags are
  throttled to 60 ms so the backend coalesces one undo step.
- **Rendering.** `parse_curve` sorts/clamps the points and forces the 0/1
  endpoints; `curve_lut` uses monotone cubic (Fritsch-Carlson) interpolation so
  steep segments do not overshoot or invert. The master LUT is composed with
  each channel LUT, so a pixel costs one lookup per channel.
- **Compatibility.** Projects that only have the old `shadows`/`midtones`/
  `highlights` values still render through `apply_curves`; the editor samples
  those weights into a 9-point curve for display, and the first edit stores a
  real curve which then takes precedence. `EFFECT_PARAMS` no longer lists the
  three sliders.
- **Not animated yet.** Whole-curve keyframes are not implemented; numeric
  effect params remain the animatable ones.
- Tests: `parse_curve_sorts_clamps_and_skips_junk`,
  `identity_curve_maps_every_level_to_itself`,
  `curve_lut_is_monotone_and_lifts_the_midpoint`,
  `channel_curves_leave_other_channels_and_alpha_alone`,
  `curves_without_stored_text_return_false_for_legacy_fallback`.

### Effect workflow: browser and stack reordering (2026-12-14)
- **Browser.** `EFFECT_PRESETS` became `EFFECT_LIBRARY` (`{name, category}`) using
  the six existing groups as categories. The Effects panel gained a search box
  and category chips (`All`, `Favourites`, Blur, Colour, Stylise, Light, Distort,
  Composite); `filteredEffects` combines the category, favourites and a
  case-insensitive name search. Chips are now a `<div>` wrapping an apply
  `<button>` and a favourite `<button>` (nested buttons are invalid HTML), with a
  zero-result state and a **Clear filters** action.
- **Favourites.** Persisted in `localStorage["openflow.effect-favorites"]`
  (parsed defensively on load) and toggled with a star; the `Favourites` chip
  lists them in library order.
- **Reorder.** `move_effect(effect_id, delta)` and
  `move_layer_effect(layer_id, effect_id, delta)` remove and re-insert an entry
  in the project / layer effect vector, clamped at the edges, one history step
  per move; the layer variant enforces the locked check and reaches pre-comp
  layers via `layer_any`/`layer_mut_any`. The compositor already walks the vector
  in order, so no pass code changed. UI adds `↑`/`↓` buttons to every applied
  effect, disabled at the ends and while the layer is locked.
- No new tests: reordering is a bounds-checked remove/insert with no pure helper
  worth extracting. `tsc --noEmit` and `vite build` pass and the new Rust block
  is `rustfmt --edition 2021` clean; CI is still unavailable.
- Deliberately deferred: applying the same effect twice. `ActiveEffect` is keyed
  by `effect_id` (and effect-param keyframes use `effect:<id>:<param>`), so
  duplicates need per-instance IDs across the commands, keyframe targets and UI.

### Timeline markers (2026-12-16)
- **Schema.** `openflow_core::Marker { id, time, name }`; `Project.markers`
  is `#[serde(default, skip_serializing_if = "Vec::is_empty")]`, so older
  projects load with no markers and marker-less projects serialize unchanged.
  Two tests cover the default and a JSON round-trip.
- **Commands.** `add_marker(time, name?)` clamps the time to the composition,
  trims the optional name to 120 chars, sorts the list by time and records one
  history step; `remove_marker(markerId)` and `rename_marker(markerId, name)`
  follow the same pattern. A malformed id is an error; a missing id is a no-op.
- **UI.** The timeline toolbar gained **+ Marker** and `M` adds one at the
  playhead. Markers render as amber diamond flags on the ruler (click to seek)
  and as a chip strip above the ruler; chips seek on click, rename inline on
  double-click (Enter/blur commit, Escape cancels) and have a remove button.
  Everything is hidden while a pre-comp is open because markers use the main
  timeline's timebase.
- Markers are project-level, so they survive pre-comp edits and undo. **Ruler
  flags drag to retime** (`move_marker`, one history step on release; a plain
  click still seeks). Per-composition markers are not implemented.
- Validation: `tsc --noEmit`, `vite build`, `rustfmt --edition 2021` on the new
  blocks and `git diff --check` pass; CI is still unavailable.

### Import and finishing batch (2026-12-16)
- **Clip colour labels.** `Layer.label_color` is an optional `#rrggbb` tag
  (`serde(default, skip_serializing_if)`) written through the existing
  `update_layer` command. The Layer section has a swatch row (plus × to clear)
  and clips draw the tag as a 4 px stripe at their left edge.
- **Text wrapping and tracking.** `crates/openflow-gpu/src/text_wrap.rs` exposes
  `wrap_paragraphs(text, max_width, measure)` with tests for greedy wrapping,
  long words, explicit newlines, blank paragraphs and invalid widths.
  `TextOptions` gained `wrap` and `letter_spacing`, both baked into the text
  cache key. `Layer.text_wrap` (default off) and `Layer.letter_spacing` (default
  0) are opt-in, so existing titles rasterize unchanged. The Layer section has
  Tracking, Wrap and Wrap Width controls.
- **3D LUT import.** `crates/openflow-gpu/src/lut.rs` parses `.cube` files
  (`LUT_3D_SIZE` 2..=64, optional domain, red-fastest ordering), samples with
  trilinear interpolation and caches parsed LUTs by path + mtime + length.
  The new `lut` effect reads its `path` text parameter and blends by `amount`;
  `choose_lut_path` opens the file picker and the effect card shows the file
  name plus a Browse button. A missing file is a no-op.
- **Subtitle import.** `crates/openflow-core/src/subtitles.rs` parses SRT
  (BOM/CRLF, dot milliseconds, multiline cues, overlap/ordering) with unit
  tests. `import_subtitles` opens a picker and creates one styled Text layer per
  cue on the main timeline: centred, bottom-weighted, white with a black
  outline, wrapped to 82% of the composition, amber label. Add Layer has an
  **Import Subtitles…** entry; importing is refused while a pre-comp is open.
- **Duplicate effects.** `ActiveEffect` gained a persisted `id` (Uuid, defaulted
  for older projects). Commands resolve an instance by id first and fall back to
  the effect name, so old keyframe targets and callers keep working.
  `duplicate_effect` / `duplicate_layer_effect` insert a copy with a fresh id and
  a ⧉ button on each applied effect. Static parameters are independent; because
  keyframe targets stay name-based (`effect:<id>:<param>`), two copies share one
  animation curve — per-instance curves need a target-format migration.
- Validation: `tsc --noEmit`, `vite build` (304.64 KB JS / 43.27 KB CSS),
  `rustfmt --edition 2021` on the new blocks and `git diff --check` pass. Rust
  still cannot be compiled locally; CI remains the validator.

### Validation status
- `tsc --noEmit` and `vite build` pass locally.
- Every touched Rust file passes `rustfmt --emit stdout` (syntax/parse only).
- **Rust was not compiled or tested locally**: the MSVC linker (`link.exe`)
  is not installed, so `cargo check` fails before type checking. CI is the
  only real Rust validator and could not run: on 2026-12-14 every dispatched
  run (including `main` at the exact `e8388a0` commit that passed on
  2026-12-11) finished in ~6 s with both jobs reporting zero steps, i.e. no
  runner ever started. That is an account/quota problem, not a code problem;
  re-dispatch `build.yml` with `bundle=false` on `integration/p0` once Actions
  is running again.
- Known risks: effect-param target strings must match between UI and compositor;
  roll-trim neighbour selection approximates tracks by layer-type family; GPU
  compositing remains a follow-up.
- The keyframe clock mismatch noted in earlier revisions is fixed in this pass:
  keyframes are layer-local everywhere (evaluation, editing, marker placement).
