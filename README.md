# OPENFLOW

Layer-based video editor — Rust backend (Tauri 2.0) + Web frontend, built via GitHub Actions.

## Architecture
- **Rust core** (`crates/openflow-core`): timeline, layers, keyframes, project I/O
- **GPU** (`crates/openflow-gpu`): wgpu compute shaders (WGSL)
- **ML** (`crates/openflow-ml`): ONNX inference (depth/roto) — models converted from reference APK
- **Media** (`crates/openflow-media`): native H.264/HEVC decode (Media Foundation + bundled libde265), in-process H.264/HEVC export (HEVC falls back to H.264 when the OS encoder is missing), and pure-Rust audio decode (symphonia) played through cpal; no external executables
- **Frontend** (`src/`): React + TypeScript + Vite
- **Backend** (`src-tauri/`): Tauri 2.0 commands

## Build
GitHub Actions builds Windows installers on every push to `main`.
Download artifacts from the Actions tab, or build locally:

```cmd
npm install
npm run tauri build
```

## Setup locally
See `RESUME.md` for toolchain and model-conversion steps.
