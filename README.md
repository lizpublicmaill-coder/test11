# LUMENIS

Desktop layer-based video editor / compositor. Tauri 2 shell, React 18 + TypeScript + Vite UI, Rust workspace backend. Everything runs in-process, with no external ffmpeg.

## Layout
| Path | Role |
|---|---|
| `crates/lumenis-core` | project model, keyframes + 19 easings, `.lumproj` I/O with portable paths, split/link/group/precomp ops, undo history |
| `crates/lumenis-gpu` | software compositor, 62 effects + catalog, glyph text (`ab_glyph`), PNG encoder, audio envelope, LRU cache |
| `crates/lumenis-media` | image decode, H.264 video decode (mp4 demux + OpenH264), audio decode (symphonia), mixer, WAV writer, MP4 encoder (H.264 + AAC), probing, envelope builder |
| `crates/lumenis-ml` | ONNX interface scaffolding (no runtime linked yet) |
| `crates/lumenis-engine` | app logic: state, history, render, import, export, recents/autosave, one command dispatcher |
| `src-tauri` | thin Tauri shell: generic `call` command, export worker, cpal audio preview |
| `src/` | React editor |

## Develop
```
npm install
cargo run -p lumenis-engine --example devserver   # backend on :7878 (browser dev, no desktop deps)
npm run dev                                        # UI on :1420
cargo test --workspace --exclude lumenis-app      # Rust tests
npm run build                                      # tsc + vite
npx tauri dev | npx tauri build                    # desktop (needs WebView2 on Windows)
```

## Status
Working and covered by tests (25+ Rust tests, `ffmpeg` used only as a test oracle, never by the app):
- Project lifecycle, undo/redo with coalescing, autosave recovery, relink, timeline editing (move, trim, ripple, **roll trim with Alt+drag on a clip's right edge**, snap, split, link, group, pre-comps, markers, copy/paste).
- All layer types, 16 blend modes, masks, transitions, adjustment layers, track mattes, motion blur, 62 effects, parenting with Null layers, 2.5D layers with a camera (depth of field), point/ambient lights and depth sorting, per-project time tracking, audio-reactive beat effects (deterministic 60 Hz envelope shared by preview and export), real glyph text with 12 animation presets.
- **Video decode:** H.264 in MP4/MOV/M4V (OpenH264, statically linked). Frame-exact against ffmpeg for baseline, High, Main, B-frames and B-pyramid, including random access and backward seeks. BT.601/709 limited range, 8-bit.
- **Export:** MP4 (H.264 + AAC-LC, audio interleaved, audio-only mode, quality or bitrate rate control, scale, fps override, range), PNG still, PNG sequence, WAV; progress, cancel, partial files removed.
- Desktop shell compiles and launches (Tauri 2, cpal audio thread).

Known limits:
- **HEVC** decode/encode is not available (no free in-process codec bundled); the UI offers H.264 only. H.264 is the only decodable video codec; MKV/WebM video is not demuxed.
- Audio decode covers AAC/MP3/Vorbis/FLAC/ALAC/PCM; Opus/AC-3/E-AC-3/DTS are not decoded.
- 10/12-bit and 4:2:2 H.264 are not supported by OpenH264.
- Effect notes: Optical Flow is block-matching interpolation between source frames (good for small motion, not a full dense-flow solver). Displacement Map takes its map from procedural noise or the layer's own luma, not from another layer. Alpha Matte, Luma Matte and Blend Modes are layer properties (Track Matte and Blend in the inspector); Difference Matte and Light Wrap are effects that read the layer directly above in the list. Echo, Motion Trail and Motion Blur only show on layers that move.
- 3D scope: layers are flat planes placed in 3D (2.5D). There are no 3D models, extrusion, reflections or cast shadows. Lights shade 3D layers (Lambert, per pixel); depth of field is a blur by distance from the focus plane. Only consecutive 3D layers are depth-sorted, and not when a track matte is involved. Parenting follows the parent's movement relative to its pose at its own start, so a child never jumps when you pick a parent; keep Camera layers at 100% scale.
- Rendering is CPU-only: about 0.5 s per 1080p frame with video, motion blur and several effects in a release build (a 6 s 1080p30 export took ~96 s). Preview uses draft half-resolution and a frame cache.
- ONNX depth/roto (`lumenis-ml`) is an interface stub with no runtime linked.
- Windows installers come from CI (`.github/workflows/ci.yml`); this workspace only built and ran the Linux desktop binary.

## Credits

The home screen, pill-style layer rows, outlined add button and playhead time chip take design inspiration from
[AbsentMotion](https://github.com/Comett1225/AbsentMotion) (Apache License 2.0). No code or assets were copied; all
implementations in this repository are original.
