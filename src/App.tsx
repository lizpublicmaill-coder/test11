import { useState, useCallback, useRef, useEffect } from "react";
import type {
  ReactNode,
  PointerEvent as ReactPointerEvent,
  MouseEvent as ReactMouseEvent,
  FocusEvent as ReactFocusEvent,
  KeyboardEvent as ReactKeyboardEvent,
} from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";

// ─── Backend Types (mirror openflow-core serde output) ───────────────────────
interface Point { x: number; y: number }
interface Keyframe<T> { time: number; value: T; easing: string }
interface LayerAnimation {
  position: Keyframe<Point>[];
  scale: Keyframe<Point>[];
  rotation: Keyframe<number>[];
  opacity: Keyframe<number>[];
  /** Generic animated params keyed by target: `volume`, `effect:<id>:<param>`. */
  params?: Record<string, Keyframe<number>[]>;
}
// Mirrors `openflow_core::Mask`. Position/size are normalised layer-box
// coordinates (0..1), feather is in composition pixels.
interface Mask {
  enabled: boolean;
  kind: "rectangle" | "ellipse" | string;
  x: number; y: number;
  w: number; h: number;
  rotation: number;
  feather: number;
  opacity: number;
  inverted: boolean;
}
// Mirrors `openflow_core::TransitionSpec`. `duration` is clamped to
// 0.05..=min(5, layer.duration) by the renderer.
interface TransitionSpec {
  kind: string;
  duration: number;
  easing?: string | null;
}
interface Layer {
  id: string;
  name: string;
  layerType: "Video" | "Image" | "Text" | "Shape" | "Audio" | "Null" | "Precomp";
  enabled: boolean;
  locked: boolean;
  visible: boolean;
  startTime: number;
  duration: number;
  animation: LayerAnimation;
  blendMode: string;
  x: number; y: number; z: number;
  width: number; height: number;
  rotationZ: number;
  mediaPath?: string | null;
  mediaOffset?: number | null;
  mediaDuration?: number | null;
  volume?: number | null;
  muted?: boolean | null;
  solo?: boolean | null;
  fadeIn?: number | null;
  fadeOut?: number | null;
  pan?: number | null;
  speed?: number | null;
  labelColor?: string | null;
  textContent?: string | null;
  fontSize?: number | null;
  color?: string | null;
  shapeType?: string | null;
  fill?: string | null;
  fontFamily?: string | null;
  bold?: boolean | null;
  italic?: boolean | null;
  textAlign?: string | null;
  lineHeight?: number | null;
  letterSpacing?: number | null;
  textWrap?: boolean | null;
  strokeColor?: string | null;
  strokeWidth?: number | null;
  shadowColor?: string | null;
  shadowBlur?: number | null;
  shadowOffset?: Point | null;
  effects?: ActiveEffect[];
  mask?: Mask | null;
  transitionIn?: TransitionSpec | null;
  transitionOut?: TransitionSpec | null;
  groupId?: string | null;
  linkGroup?: string | null;
  precompId?: string | null;
}
interface Composition {
  width: number;
  height: number;
  fps: number;
  duration: number;
  backgroundColor: string;
  name: string;
  masterVolume?: number | null;
}
interface ActiveEffect {
  id: string;
  effectId: string;
  params: Record<string, unknown>;
  enabled: boolean;
}
interface Precomp {
  id: string;
  name: string;
  width: number;
  height: number;
  duration: number;
  backgroundColor?: string | null;
  layers: Layer[];
  effects: ActiveEffect[];
}
interface Marker {
  id: string;
  time: number;
  name: string;
}
interface Project {
  id: string;
  name: string;
  createdAt: number;
  updatedAt: number;
  composition: Composition;
  layers: Layer[];
  effects: ActiveEffect[];
  precomps?: Precomp[];
  markers?: Marker[];
}
interface AutosaveInfo {
  path: string;
  savedAt: number;
  projectName: string;
}
interface RecentProject {
  path: string;
  name: string;
  width: number;
  height: number;
  fps: number;
  duration: number;
  updatedAt: number;
  thumbnail?: string | null;
}
interface MissingMedia {
  layerId: string;
  name: string;
  path: string;
}
interface RelinkReport {
  matched: number;
  remaining: number;
}
interface AudioClipSpec {
  path: string;
  start: number;
  duration: number;
  offset: number;
  gain: number;
  speed: number;
  sourceDuration: number | null;
  fadeIn: number;
  fadeOut: number;
  pan: number;
  volumeKeys?: { time: number; value: number }[];
}
interface EvaluatedTransform {
  x: number; y: number;
  scaleX: number; scaleY: number;
  rotation: number; opacity: number;
}

type Tool = "selection" | "hand" | "zoom";
type AnimProperty = "position" | "scale" | "rotation" | "opacity";
type EffectScope = "project" | "layer";

const EASING_OPTIONS = [
  "Linear",
  "EaseInQuad", "EaseOutQuad", "EaseInOutQuad",
  "EaseInCubic", "EaseOutCubic", "EaseInOutCubic",
  "EaseInExpo", "EaseOutExpo", "EaseInOutExpo",
  "EaseInBack", "EaseOutBack", "EaseInOutBack",
  "EaseInElastic", "EaseOutElastic", "EaseInOutElastic",
  "EaseInBounce", "EaseOutBounce", "EaseInOutBounce",
] as const;

/// Layer list of a composition (`null` selects the main composition).
function layersForComp(project: Project, compId: string | null): Layer[] {
  if (!compId) return project.layers;
  return (project.precomps ?? []).find(precomp => precomp.id === compId)?.layers ?? [];
}

/// Maximum pre-comp nesting, mirroring `openflow_core::MAX_PRECOMP_DEPTH`.
const MAX_PRECOMP_DEPTH = 8;

// Effective audio gain of a layer, mirroring `Layer::effective_gain`: mute
// wins, otherwise volume is clamped to the mixer's 0..=4 range.
function layerGain(layer: Layer): number {
  if (layer.muted) return 0;
  const volume = layer.volume ?? 1;
  return Math.max(0, Math.min(4, Number.isFinite(volume) ? volume : 1));
}

// One media layer mapped onto the active composition's timeline.
interface FlatAudio {
  layer: Layer;
  path: string;
  /// Clip start/duration in the active composition's seconds.
  start: number;
  duration: number;
  /// Cumulative speed of the containing pre-comps.
  containerScale: number;
  /// Product of the containing pre-comp layers' gains.
  gainScale: number;
}

// Walk `layers` and flatten every media layer, including the ones inside nested
// pre-comps, onto the active composition's timeline.
//
// Mirrors `flatten_audio_layers` in `src-tauri/src/export.rs` so preview and
// export hear the same clips. `offset` is the timeline time of the container's
// local zero, `timeScale` converts container-local seconds to timeline seconds,
// and `limit` clamps clips to the enclosing pre-comp layer's out point. Without
// this the preview mixer would drop audio that lives inside a pre-comp while
// export played it.
function flattenAudioLayers(
  project: Project,
  layers: Layer[],
  offset: number,
  timeScale: number,
  gainScale: number,
  depth: number,
  limit: number,
  out: FlatAudio[],
): void {
  if (depth > MAX_PRECOMP_DEPTH) return;
  for (const layer of layers) {
    if (!layer.visible || !layer.enabled || layer.duration <= 0) continue;
    const start = offset + Math.max(0, layer.startTime) / timeScale;
    const end = Math.min(start + layer.duration / timeScale, limit);
    if (!(end > start)) continue;
    if (layer.layerType === "Precomp") {
      const precomp = layer.precompId
        ? (project.precomps ?? []).find(entry => entry.id === layer.precompId)
        : undefined;
      if (!precomp) continue;
      const speed = clampSpeed(layer.speed ?? 1);
      const sourceIn = layer.mediaOffset ?? 0;
      // `source_time_from_local` maps local elapsed seconds into the nested
      // comp; invert it to place the nested zero.
      const innerOffset = offset + (layer.startTime - sourceIn / speed) / timeScale;
      flattenAudioLayers(
        project,
        precomp.layers,
        innerOffset,
        timeScale * speed,
        gainScale * layerGain(layer),
        depth + 1,
        end,
        out,
      );
      continue;
    }
    if (layer.layerType !== "Video" && layer.layerType !== "Audio") continue;
    if (!layer.mediaPath) continue;
    out.push({
      layer,
      path: layer.mediaPath,
      start,
      duration: end - start,
      containerScale: timeScale,
      gainScale,
    });
  }
}

// Per-layer playback speed range, mirrored by `openflow-core`.
const MIN_SPEED = 0.1;
const MAX_SPEED = 8.0;
const SPEED_PRESETS = [0.25, 0.5, 1, 2, 4] as const;

function clampSpeed(value: number): number {
  if (!Number.isFinite(value)) return 1;
  return Math.min(MAX_SPEED, Math.max(MIN_SPEED, value));
}

interface KeyframePatch {
  x?: number;
  y?: number;
  easing?: string;
  newTime?: number;
}

interface SelectionMods {
  ctrlKey: boolean;
  metaKey: boolean;
  shiftKey: boolean;
}

interface LayerSelection {
  ids: string[];
  primary: string | null;
  anchor: string | null;
}

interface LayerDragState {
  startX: number;
  // Timeline pixels per composition second captured at pointer-down, so a
  // pointer delta converts to seconds at the zoom level the drag started at.
  pixelsPerSecond: number;
  layerIds: string[];
  startTimes: Map<string, number>;
  minStart: number;
  // The grabbed layer supplies the edges snapping locks onto; every selected
  // layer then moves by the same delta.
  grabbedId: string;
  grabbedDuration: number;
  moved: boolean;
  collapseOnClick: string | null;
}

interface TrimDragState {
  original: Layer;
  edge: "start" | "end";
  startX: number;
  pixelsPerSecond: number;
  compDuration: number;
  moved: boolean;
  /** Plain drag trims one clip; Alt ripples; Shift+Alt rolls the boundary. */
  mode: "plain" | "ripple" | "roll";
}

// Screen-space snap radius. Converted to seconds with the current pixels per
// second so the feel stays constant at any zoom level.
const SNAP_PX = 8;
const MIN_LAYER_DURATION = 0.05;

// Timeline zoom is a multiplier over "fit composition". At 1 the whole
// composition fills the clip viewport; 20 shows 1/20th of it.
const MIN_ZOOM = 1;
const MAX_ZOOM = 20;

// ─── Export types ────────────────────────────────────────────────────────────
type ExportQuality = "high" | "balanced" | "web";
type ExportCodec = "h264" | "hevc";
type ThemeMode = "dark" | "light" | "system";

const EXPORT_QUALITY: Record<ExportQuality, { crf: number; preset: string; label: string }> = {
  high: { crf: 16, preset: "slow", label: "High quality" },
  balanced: { crf: 20, preset: "medium", label: "Balanced" },
  web: { crf: 26, preset: "veryfast", label: "Smaller file" },
};

const EXPORT_MIN_SCALE = 0.1;
const EXPORT_MAX_SCALE = 2.0;
const EXPORT_MIN_FPS = 1;
const EXPORT_MAX_FPS = 240;

// "project" keeps the composition's rate; the numeric choices are common
// delivery rates, and "custom" reads a free-form input. Only the value is
// persisted — the project's own fps is never modified.
const EXPORT_FPS_CHOICES = ["project", "24", "25", "30", "50", "60", "custom"] as const;
type ExportFpsChoice = (typeof EXPORT_FPS_CHOICES)[number];

function readStoredExportScale(): number {
  const raw = window.localStorage.getItem("openflow.exportScale");
  if (raw === null || raw.trim() === "") return 1;
  const parsed = Number(raw);
  if (!Number.isFinite(parsed)) return 1;
  return Math.min(EXPORT_MAX_SCALE, Math.max(EXPORT_MIN_SCALE, parsed));
}

function readStoredExportQuality(): ExportQuality {
  const raw = window.localStorage.getItem("openflow.exportQuality");
  return raw !== null && Object.prototype.hasOwnProperty.call(EXPORT_QUALITY, raw)
    ? (raw as ExportQuality)
    : "balanced";
}

function readStoredExportAudio(): boolean {
  return window.localStorage.getItem("openflow.exportAudio") !== "false";
}

/** Sample rates the WAV writer accepts; anything else falls back to 48 kHz. */
const EXPORT_WAV_RATES = [44100, 48000, 96000] as const;

function readStoredWavRate(): number {
  const raw = Number(window.localStorage.getItem("openflow.exportWavRate"));
  return (EXPORT_WAV_RATES as readonly number[]).includes(raw) ? raw : 48000;
}

function readStoredWavBits(): 16 | 24 {
  return window.localStorage.getItem("openflow.exportWavBits") === "24" ? 24 : 16;
}

function readStoredExportFps(): ExportFpsChoice {
  const raw = window.localStorage.getItem("openflow.exportFps");
  return raw !== null && (EXPORT_FPS_CHOICES as readonly string[]).includes(raw)
    ? (raw as ExportFpsChoice)
    : "project";
}

function readStoredExportFpsCustom(): string {
  return window.localStorage.getItem("openflow.exportFpsCustom") ?? "";
}

const THEME_KEY = "openflow.theme";
const SETTINGS_KEYS = [
  THEME_KEY,
  "openflow.exportScale",
  "openflow.exportQuality",
  "openflow.exportAudio",
  "openflow.exportFps",
  "openflow.exportFpsCustom",
  "openflow.exportCodec",
  "openflow.exportBitrate",
  "openflow.exportWavRate",
  "openflow.exportWavBits",
  "openflow.snap",
  "openflow-draft-preview",
] as const;

function readStoredTheme(): ThemeMode {
  const raw = window.localStorage.getItem(THEME_KEY);
  return raw === "light" || raw === "system" || raw === "dark" ? raw : "dark";
}

function resolveTheme(mode: ThemeMode): "dark" | "light" {
  if (mode === "light" || mode === "dark") return mode;
  return window.matchMedia("(prefers-color-scheme: light)").matches ? "light" : "dark";
}

/** Resolve the fps select into a concrete rate, falling back to the project. */
function resolveExportFps(
  choice: ExportFpsChoice,
  custom: string,
  projectFps: number
): number {
  const fallback = Number.isFinite(projectFps)
    ? Math.min(EXPORT_MAX_FPS, Math.max(EXPORT_MIN_FPS, projectFps))
    : 30;
  if (choice === "project") return fallback;
  const parsed = Number(choice === "custom" ? custom : choice);
  if (!Number.isFinite(parsed)) return fallback;
  return Math.min(EXPORT_MAX_FPS, Math.max(EXPORT_MIN_FPS, parsed));
}

/** Swap a path's extension (or append one), leaving directories untouched. */
function replaceExtension(path: string, extension: string): string {
  const trimmed = path.trim();
  if (!trimmed) return path;
  const slash = Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\"));
  const dot = trimmed.lastIndexOf(".");
  if (dot > slash) return `${trimmed.slice(0, dot)}.${extension}`;
  return `${trimmed}.${extension}`;
}

/** Clamp a typed range value to [0, duration]; invalid text clears the point. */
function clampRangeSeconds(value: number, duration: number): number | null {
  if (!Number.isFinite(value)) return null;
  return Math.min(Math.max(value, 0), Math.max(duration, 0));
}

interface ExportProgress {
  frame: number;
  total: number;
  phase: string;
  width: number;
  height: number;
  output: string;
}

interface ExportResult {
  output: string;
  codec: string;
  fallback: string | null;
}

interface ExportJob {
  id: number;
  path: string;
  width: number;
  height: number;
  frames: number;
  codec?: string;
  status: "done" | "cancelled" | "failed";
}

// ─── Icons ───────────────────────────────────────────────────────────────────
const IconSelection = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor">
    <path d="M3 1l10 6-4 1 3 5-5-3-3 4z" />
  </svg>
);
const IconHand = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor">
    <path d="M7 1a1 1 0 0 0-1 1v3.586L4.293 4.29A1 1 0 0 0 2.88 5.71l3.5 3.5a1 1 0 0 0 .71.29H7V14a1 1 0 1 0 2 0V9.5h.29a1 1 0 0 0 .71-.29l3.5-3.5a1 1 0 1 0-1.42-1.42L9 6.586V2a1 1 0 0 0-1-1z" />
  </svg>
);
const IconZoom = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor">
    <path d="M11.742 10.344a6.5 6.5 0 1 0-1.397 1.398h-.001l3.85 3.85a1 1 0 0 0 1.415-1.414l-3.85-3.85zm-5.242.656a5 5 0 1 1 0-10 5 5 0 0 1 0 10z" />
  </svg>
);
const IconMagnet = () => (
  <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.6">
    <path d="M3 2v5a5 5 0 0 0 10 0V2" />
    <path d="M3 2h3M10 2h3" />
    <path d="M3 5h3M10 5h3" />
  </svg>
);
const IconPlay = () => (
  <svg width="12" height="12" viewBox="0 0 16 16" fill="currentColor"><path d="M4 2l10 6-10 6z" /></svg>
);
const IconPause = () => (
  <svg width="12" height="12" viewBox="0 0 16 16" fill="currentColor">
    <rect x="3" y="2" width="4" height="12" /><rect x="9" y="2" width="4" height="12" />
  </svg>
);
const IconStart = () => (
  <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5">
    <path d="M3 2l7 6-7 6" /><path d="M12 2v12" />
  </svg>
);
const IconFrame = () => (
  <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5">
    <rect x="2" y="2" width="12" height="12" rx="1" />
  </svg>
);
const IconLoop = () => (
  <svg width="12" height="12" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round">
    <path d="M11.5 2.5l2 2-2 2" />
    <path d="M2.5 8V7a2.5 2.5 0 0 1 2.5-2.5h8.5" />
    <path d="M4.5 13.5l-2-2 2-2" />
    <path d="M13.5 8v1a2.5 2.5 0 0 1-2.5 2.5H2.5" />
  </svg>
);
const IconSearch = () => (
  <svg width="12" height="12" viewBox="0 0 16 16" fill="currentColor">
    <path d="M11.742 10.344a6.5 6.5 0 1 0-1.397 1.398h-.001l3.85 3.85a1 1 0 0 0 1.415-1.414l-3.85-3.85zm-5.242.656a5 5 0 1 1 0-10 5 5 0 0 1 0 10z" />
  </svg>
);
const IconEye = () => (
  <svg width="11" height="11" viewBox="0 0 16 16" fill="currentColor">
    <path d="M8 3C4.5 3 1.5 6 1 8c.5 2 3.5 5 7 5s6.5-3 7-5c-.5-2-3.5-5-7-5zm0 8a3 3 0 1 1 0-6 3 3 0 0 1 0 6z" />
  </svg>
);
const IconLock = () => (
  <svg width="11" height="11" viewBox="0 0 16 16" fill="currentColor">
    <rect x="3" y="7" width="10" height="7" rx="1" />
    <path d="M5 7V4a3 3 0 0 1 6 0v3" stroke="currentColor" strokeWidth="1.5" fill="none" />
  </svg>
);
const IconSolo = () => (
  <svg width="11" height="11" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.2">
    <circle cx="8" cy="8" r="6" />
  </svg>
);
const IconAudio = () => (
  <svg width="11" height="11" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4">
    <path d="M8 2v8" /><path d="M4 6v4" /><path d="M12 4v8" />
  </svg>
);
const IconUndo = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round">
    <path d="M3 7h6.5a3.5 3.5 0 0 1 0 7H6.5" />
    <path d="M6 4 3 7l3 3" />
  </svg>
);
const IconRedo = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round">
    <path d="M13 7H6.5a3.5 3.5 0 0 0 0 7h3" />
    <path d="m10 4 3 3-3 3" />
  </svg>
);
const IconEffect = () => (
  <svg width="12" height="12" viewBox="0 0 16 16" fill="currentColor">
    <circle cx="8" cy="8" r="2" />
    <path d="M8 1v3M8 12v3M1 8h3M12 8h3M2.5 2.5l2 2M11.5 11.5l2 2M2.5 13.5l2-2M11.5 4.5l2-2" stroke="currentColor" strokeWidth="1.2" strokeLinecap="round" />
  </svg>
);
const IconScissors = () => (
  <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round">
    <circle cx="3.5" cy="12.5" r="1.75" />
    <circle cx="12.5" cy="12.5" r="1.75" />
    <path d="M4.7 11.2 12.5 2M11.3 11.2 3.5 2" />
  </svg>
);
const IconLink = ({ broken = false }: { broken?: boolean }) => (
  <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round">
    {broken ? (
      <>
        <path d="M6.5 9.5 4.8 11.2a2.3 2.3 0 0 1-3.3-3.3L3.2 6.2" />
        <path d="M9.5 6.5l1.7-1.7a2.3 2.3 0 0 1 3.3 3.3l-1.7 1.7" />
        <path d="M6 2l.8 1.4M10 14l-.8-1.4" />
      </>
    ) : (
      <>
        <path d="M6.5 9.5 9.5 6.5" />
        <path d="M6.8 5.2 8.5 3.5a2.6 2.6 0 0 1 3.7 3.7L10.5 9" />
        <path d="M9.2 10.8 7.5 12.5a2.6 2.6 0 0 1-3.7-3.7L5.5 7" />
      </>
    )}
  </svg>
);

// KeyFlow-style rail/toolbar glyphs (original, drawn for OPENFLOW).
const IconGrid = () => (
  <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.3">
    <rect x="2" y="2" width="12" height="12" rx="2" />
    <path d="M2 6h12M2 10h12M6 2v12M10 2v12" />
  </svg>
);
const IconLayers = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinejoin="round">
    <path d="m8 2 6 3.2L8 8.4 2 5.2 8 2Z" />
    <path d="m2 8.4 6 3.2 6-3.2M2 11.4l6 3.2 6-3.2" />
  </svg>
);
const IconSliders = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round">
    <path d="M3 4h10M3 8h10M3 12h10" />
    <circle cx="6" cy="4" r="1.5" fill="currentColor" stroke="none" />
    <circle cx="10.5" cy="8" r="1.5" fill="currentColor" stroke="none" />
    <circle cx="5" cy="12" r="1.5" fill="currentColor" stroke="none" />
  </svg>
);
const IconSpark = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinejoin="round">
    <path d="M8 1.8 9.6 6l4.2 1.6-4.2 1.6L8 13.4 6.4 9.2 2.2 7.6 6.4 6 8 1.8Z" />
  </svg>
);
const IconBack = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
    <path d="M9.5 3.5 5 8l4.5 4.5" />
  </svg>
);
const IconSave = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinejoin="round">
    <path d="M3 2.5h8l2 2v9H3v-11Z" />
    <path d="M5.5 2.5v3.5h5V2.5M5.5 13.5V9.5h5v4" />
  </svg>
);
const IconOpen = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinejoin="round">
    <path d="M2 4.5h4l1.2 1.5H14v6.5H2V4.5Z" />
  </svg>
);
const IconExport = () => (
  <svg width="13" height="13" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">
    <path d="M8 10.5V2.5M4.8 5.6 8 2.4l3.2 3.2M2.5 10v3.5h11V10" />
  </svg>
);

const IconGear = () => (
  <svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.35" strokeLinecap="round" strokeLinejoin="round">
    <circle cx="8" cy="8" r="2.3" />
    <path d="M8 1.8v1.2M8 13v1.2M1.8 8H3M13 8h1.2M3.5 3.5l.85.85M11.65 11.65l.85.85M12.5 3.5l-.85.85M4.35 11.65l-.85.85" />
  </svg>
);

// ─── Constants ───────────────────────────────────────────────────────────────
interface EffectEntry {
  name: string;
  category: string;
}

const EFFECT_LIBRARY: EffectEntry[] = [
  // ── Blur & sharpness ──
  { name: "Gaussian Blur", category: "Blur" },
  { name: "Motion Blur", category: "Blur" },
  { name: "Radial Blur", category: "Blur" },
  // ── Colour ──
  { name: "Brightness-Contrast", category: "Colour" },
  { name: "Color Balance", category: "Colour" },
  { name: "Levels", category: "Colour" },
  { name: "Curves", category: "Colour" },
  { name: "LUT", category: "Colour" },
  { name: "Saturation", category: "Colour" },
  { name: "Vibrance", category: "Colour" },
  { name: "Hue Rotate", category: "Colour" },
  { name: "Temperature", category: "Colour" },
  { name: "Exposure", category: "Colour" },
  { name: "Grayscale", category: "Colour" },
  { name: "Sepia", category: "Colour" },
  { name: "Invert", category: "Colour" },
  { name: "Posterize", category: "Colour" },
  { name: "Solarize", category: "Colour" },
  { name: "Color Phase", category: "Colour" },
  { name: "Gradient Map", category: "Colour" },
  { name: "Shadow Highlight", category: "Colour" },
  // ── Stylise ──
  { name: "Noise", category: "Stylise" },
  { name: "Film Grain", category: "Stylise" },
  { name: "Sharpen", category: "Stylise" },
  { name: "Pixelate", category: "Stylise" },
  { name: "Mosaic", category: "Stylise" },
  { name: "Edge Detect", category: "Stylise" },
  { name: "Emboss", category: "Stylise" },
  { name: "Threshold", category: "Stylise" },
  { name: "Dither", category: "Stylise" },
  { name: "Halftone", category: "Stylise" },
  { name: "Scanlines", category: "Stylise" },
  { name: "CRT", category: "Stylise" },
  { name: "Glitch", category: "Stylise" },
  { name: "VHS", category: "Stylise" },
  { name: "Datamosh", category: "Stylise" },
  { name: "Old Film", category: "Stylise" },
  // ── Light ──
  { name: "Glow", category: "Light" },
  { name: "Bloom", category: "Light" },
  { name: "Lens Flare", category: "Light" },
  { name: "Vignette", category: "Light" },
  // ── Distortion ──
  { name: "Distort", category: "Distort" },
  { name: "Fish Eye", category: "Distort" },
  { name: "Warp", category: "Distort" },
  { name: "Twirl", category: "Distort" },
  { name: "Ripple", category: "Distort" },
  { name: "Glass", category: "Distort" },
  { name: "Kaleidoscope", category: "Distort" },
  { name: "Mirror", category: "Distort" },
  { name: "Spherize", category: "Distort" },
  // ── Composite ──
  { name: "Chromatic Aberration", category: "Composite" },
  { name: "Depth of Field", category: "Composite" },
  { name: "Tilt Shift", category: "Composite" },
  { name: "Opacity", category: "Composite" },
  { name: "Tile Repeat", category: "Composite" },
  // ── Beat (time-driven, Rust clip-local clock) ──
  { name: "Blink", category: "Beat" },
  { name: "Pulse Opacity", category: "Beat" },
  { name: "Strobe Flash", category: "Beat" },
  { name: "Beat Glow", category: "Beat" },
  // ── Move ──
  { name: "Oscillate", category: "Move" },
  { name: "Spin", category: "Move" },
  // ── Keying ──
  { name: "Chroma Key", category: "Keying" },
  { name: "Luma Key", category: "Keying" },
];

const EFFECT_CATEGORIES = ["All", "Favourites", "Blur", "Colour", "Stylise", "Light", "Distort", "Composite", "Beat", "Move", "Keying"];

interface EffectParam {
  key: string;
  label: string;
  min: number;
  max: number;
  step: number;
  default: number;
}

const EFFECT_PARAMS: Record<string, EffectParam[]> = {
  gaussian_blur: [
    { key: "radius", label: "Radius", min: 0, max: 64, step: 0.5, default: 2 },
  ],
  chromatic_aberration: [
    { key: "intensity", label: "Intensity", min: 0, max: 64, step: 0.5, default: 2 },
  ],
  brightness_contrast: [
    { key: "brightness", label: "Brightness", min: -1, max: 1, step: 0.01, default: 0 },
    { key: "contrast", label: "Contrast", min: -1, max: 1, step: 0.01, default: 0 },
  ],
  color_balance: [
    { key: "red", label: "Red", min: -1, max: 1, step: 0.01, default: 0 },
    { key: "green", label: "Green", min: -1, max: 1, step: 0.01, default: 0 },
    { key: "blue", label: "Blue", min: -1, max: 1, step: 0.01, default: 0 },
  ],
  lut: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 1 },
  ],
  levels: [
    { key: "gamma", label: "Gamma", min: 0.1, max: 5, step: 0.01, default: 1 },
    { key: "min", label: "Min", min: 0, max: 1, step: 0.01, default: 0 },
    { key: "max", label: "Max", min: 0, max: 1, step: 0.01, default: 1 },
  ],
  noise: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.06 },
  ],
  sharpen: [
    { key: "amount", label: "Amount", min: 0, max: 2, step: 0.01, default: 0.6 },
  ],
  pixelate: [
    { key: "block", label: "Block Size", min: 1, max: 256, step: 1, default: 8 },
  ],
  glow: [
    { key: "radius", label: "Radius", min: 0, max: 64, step: 0.5, default: 6 },
    { key: "amount", label: "Amount", min: 0, max: 2, step: 0.01, default: 0.55 },
  ],
  bloom: [
    { key: "threshold", label: "Threshold", min: 0, max: 1, step: 0.01, default: 0.7 },
    { key: "radius", label: "Radius", min: 0, max: 64, step: 0.5, default: 10 },
    { key: "amount", label: "Amount", min: 0, max: 2, step: 0.01, default: 0.5 },
  ],
  distort: [
    { key: "strength", label: "Strength", min: 0, max: 30, step: 0.1, default: 6 },
    { key: "frequency", label: "Frequency", min: 1, max: 100, step: 1, default: 24 },
  ],
  lens_flare: [
    { key: "intensity", label: "Intensity", min: 0, max: 2, step: 0.01, default: 0.6 },
    { key: "radius", label: "Radius", min: 0, max: 1, step: 0.01, default: 0.35 },
  ],
  depth_of_field: [
    { key: "amount", label: "Blur", min: 0, max: 64, step: 0.5, default: 8 },
    { key: "focus_x", label: "Focus X", min: 0, max: 1, step: 0.01, default: 0.5 },
    { key: "focus_y", label: "Focus Y", min: 0, max: 1, step: 0.01, default: 0.5 },
    { key: "range", label: "Sharp Range", min: 0.05, max: 1, step: 0.01, default: 0.35 },
  ],
  tilt_shift: [
    { key: "amount", label: "Blur", min: 0, max: 64, step: 0.5, default: 10 },
    { key: "focus", label: "Focus Y", min: 0, max: 1, step: 0.01, default: 0.5 },
    { key: "band", label: "Sharp Band", min: 0.02, max: 0.5, step: 0.01, default: 0.15 },
  ],
  fish_eye: [
    { key: "strength", label: "Strength", min: -1, max: 1, step: 0.01, default: 0.5 },
  ],
  warp: [
    { key: "amount", label: "Amount", min: -6, max: 6, step: 0.1, default: 2 },
    { key: "radius", label: "Radius", min: 0.1, max: 1.5, step: 0.01, default: 0.8 },
  ],
  // ── Colour adjustments ──
  saturation: [
    { key: "amount", label: "Amount", min: -1, max: 2, step: 0.01, default: 0.3 },
  ],
  vibrance: [
    { key: "amount", label: "Amount", min: -1, max: 2, step: 0.01, default: 0.3 },
  ],
  hue_rotate: [
    { key: "angle", label: "Angle", min: 0, max: 360, step: 1, default: 30 },
  ],
  temperature: [
    { key: "temp", label: "Warmth", min: -1, max: 1, step: 0.01, default: 0 },
  ],
  posterize: [
    { key: "levels", label: "Levels", min: 2, max: 32, step: 1, default: 8 },
  ],
  invert: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 1 },
  ],
  grayscale: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 1 },
  ],
  exposure: [
    { key: "ev", label: "EV", min: -3, max: 3, step: 0.1, default: 0 },
  ],
  sepia: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.7 },
  ],
  solarize: [
    { key: "threshold", label: "Threshold", min: 0, max: 1, step: 0.01, default: 0.5 },
  ],
  color_phase: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.5 },
  ],
  // ── Stylise ──
  vignette: [
    { key: "amount", label: "Darken", min: 0, max: 2, step: 0.01, default: 0.7 },
    { key: "roundness", label: "Roundness", min: 0, max: 1, step: 0.01, default: 0.5 },
  ],
  edge_detect: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 1 },
  ],
  emboss: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.7 },
  ],
  threshold: [
    { key: "level", label: "Level", min: 0, max: 1, step: 0.01, default: 0.5 },
  ],
  halftone: [
    { key: "dot_size", label: "Dot Size", min: 2, max: 32, step: 0.5, default: 6 },
    { key: "angle", label: "Angle", min: 0, max: 360, step: 5, default: 45 },
  ],
  scanlines: [
    { key: "thickness", label: "Thickness", min: 1, max: 16, step: 1, default: 2 },
    { key: "opacity", label: "Opacity", min: 0, max: 1, step: 0.01, default: 0.5 },
  ],
  film_grain: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.15 },
    { key: "size", label: "Size", min: 1, max: 8, step: 0.5, default: 2 },
  ],
  crt: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.5 },
  ],
  dither: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 1 },
  ],
  // ── Composite / distortion ──
  motion_blur: [
    { key: "length", label: "Length", min: 0, max: 128, step: 1, default: 10 },
    { key: "angle", label: "Angle", min: 0, max: 360, step: 1, default: 0 },
  ],
  radial_blur: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.3 },
  ],
  mirror: [
    { key: "horizontal", label: "Horizontal", min: 0, max: 1, step: 1, default: 0 },
    { key: "vertical", label: "Vertical", min: 0, max: 1, step: 1, default: 0 },
  ],
  kaleidoscope: [
    { key: "segments", label: "Segments", min: 2, max: 32, step: 1, default: 8 },
    { key: "angle", label: "Angle", min: 0, max: 360, step: 1, default: 0 },
  ],
  mosaic: [
    { key: "block_size", label: "Block Size", min: 2, max: 128, step: 1, default: 16 },
  ],
  glass: [
    { key: "strength", label: "Strength", min: 0, max: 32, step: 0.5, default: 6 },
  ],
  ripple: [
    { key: "amplitude", label: "Amplitude", min: 0, max: 64, step: 0.5, default: 8 },
    { key: "frequency", label: "Frequency", min: 0.5, max: 20, step: 0.5, default: 4 },
    { key: "phase", label: "Phase", min: 0, max: 360, step: 1, default: 0 },
  ],
  twirl: [
    { key: "amount", label: "Amount", min: -4, max: 4, step: 0.1, default: 1 },
    { key: "radius", label: "Radius", min: 0.1, max: 1.5, step: 0.01, default: 0.6 },
  ],
  glitch: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.3 },
  ],
  opacity: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 1 },
  ],
  // ── Ported batch: defaults mirror the Rust pass defaults ──
  blink: [
    { key: "frequency", label: "Frequency", min: 0.1, max: 10, step: 0.1, default: 1 },
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 1 },
  ],
  pulse_opacity: [
    { key: "frequency", label: "Frequency", min: 0.1, max: 10, step: 0.1, default: 1 },
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.7 },
  ],
  strobe_flash: [
    { key: "frequency", label: "Frequency", min: 0.1, max: 20, step: 0.1, default: 2 },
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.6 },
  ],
  beat_glow: [
    { key: "radius", label: "Radius", min: 0, max: 64, step: 0.5, default: 10 },
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.6 },
    { key: "frequency", label: "Frequency", min: 0.1, max: 10, step: 0.1, default: 1.5 },
  ],
  oscillate: [
    { key: "amount", label: "Distance", min: 0, max: 128, step: 1, default: 14 },
    { key: "frequency", label: "Frequency", min: 0.05, max: 10, step: 0.05, default: 1 },
  ],
  spin: [
    { key: "amount", label: "Degrees / Sec", min: -720, max: 720, step: 5, default: 90 },
  ],
  chroma_key: [
    { key: "red", label: "Key Red", min: 0, max: 1, step: 0.01, default: 0 },
    { key: "green", label: "Key Green", min: 0, max: 1, step: 0.01, default: 1 },
    { key: "blue", label: "Key Blue", min: 0, max: 1, step: 0.01, default: 0 },
    { key: "tolerance", label: "Tolerance", min: 0, max: 1, step: 0.01, default: 0.3 },
    { key: "feather", label: "Feather", min: 0, max: 1, step: 0.01, default: 0.2 },
  ],
  luma_key: [
    { key: "low", label: "Low", min: 0, max: 1, step: 0.01, default: 0 },
    { key: "high", label: "High", min: 0, max: 1, step: 0.01, default: 0.4 },
    { key: "feather", label: "Feather", min: 0, max: 1, step: 0.01, default: 0.1 },
    { key: "invert", label: "Invert", min: 0, max: 1, step: 1, default: 0 },
  ],
  gradient_map: [
    { key: "low_r", label: "Low Red", min: 0, max: 1, step: 0.01, default: 0.02 },
    { key: "low_g", label: "Low Green", min: 0, max: 1, step: 0.01, default: 0.03 },
    { key: "low_b", label: "Low Blue", min: 0, max: 1, step: 0.01, default: 0.12 },
    { key: "high_r", label: "High Red", min: 0, max: 1, step: 0.01, default: 1 },
    { key: "high_g", label: "High Green", min: 0, max: 1, step: 0.01, default: 0.82 },
    { key: "high_b", label: "High Blue", min: 0, max: 1, step: 0.01, default: 0.55 },
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 1 },
  ],
  shadow_highlight: [
    { key: "shadows", label: "Shadows", min: -1, max: 1, step: 0.01, default: 0.35 },
    { key: "highlights", label: "Highlights", min: -1, max: 1, step: 0.01, default: 0.25 },
  ],
  vhs: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.6 },
  ],
  datamosh: [
    { key: "amount", label: "Amount", min: 0, max: 256, step: 1, default: 32 },
    { key: "block", label: "Block Size", min: 4, max: 128, step: 1, default: 32 },
  ],
  old_film: [
    { key: "amount", label: "Amount", min: 0, max: 1, step: 0.01, default: 0.6 },
  ],
  spherize: [
    { key: "strength", label: "Strength", min: -1, max: 1, step: 0.01, default: 0.6 },
  ],
  tile_repeat: [
    { key: "columns", label: "Columns", min: 1, max: 8, step: 1, default: 3 },
    { key: "rows", label: "Rows", min: 1, max: 8, step: 1, default: 2 },
    { key: "mirror", label: "Mirror", min: 0, max: 1, step: 1, default: 0 },
  ],
};

const LAYER_TYPES: { value: string; label: string }[] = [
  { value: "video", label: "Video" },
  { value: "image", label: "Image" },
  { value: "text", label: "Text" },
  { value: "shape", label: "Shape" },
  { value: "null", label: "Null" },
  { value: "audio", label: "Audio" },
];

const BLEND_MODES = [
  "Normal",
  "Multiply",
  "Screen",
  "Overlay",
  "Darken",
  "Lighten",
  "ColorDodge",
  "ColorBurn",
  "HardLight",
  "SoftLight",
  "Difference",
  "Exclusion",
  "Hue",
  "Saturation",
  "Color",
  "Luminosity",
] as const;

const SHAPE_TYPES: { value: string; label: string }[] = [
  { value: "rectangle", label: "Rectangle" },
  { value: "ellipse", label: "Ellipse" },
  { value: "triangle", label: "Triangle" },
  { value: "star", label: "Star" },
];

function normalizeShapeType(value?: string | null): string {
  const normalized = (value ?? "").trim().toLowerCase();
  return SHAPE_TYPES.some(shape => shape.value === normalized) ? normalized : "rectangle";
}

const MASK_KINDS: { value: string; label: string }[] = [
  { value: "rectangle", label: "Rectangle" },
  { value: "ellipse", label: "Ellipse" },
];

const TEXT_ANIM_PRESETS = [
  { id: "fade_in", label: "Fade In" },
  { id: "fade_out", label: "Fade Out" },
  { id: "slide_in_left", label: "Slide Left" },
  { id: "slide_in_right", label: "Slide Right" },
  { id: "slide_in_top", label: "Slide Down" },
  { id: "slide_in_bottom", label: "Slide Up" },
  { id: "scale_up", label: "Scale Up" },
  { id: "scale_down", label: "Scale Down" },
  { id: "bounce_in", label: "Bounce In" },
  { id: "pop_in", label: "Pop In" },
  { id: "swing_in", label: "Swing In" },
  { id: "spin_in", label: "Spin In" },
];

const DEFAULT_MASK: Mask = {
  enabled: true,
  kind: "rectangle",
  x: 0.5,
  y: 0.5,
  w: 1,
  h: 1,
  rotation: 0,
  feather: 0,
  opacity: 1,
  inverted: false,
};

// Normalised mask fields shown as percentage sliders.
const MASK_PERCENT_FIELDS: { key: "x" | "y" | "w" | "h"; label: string }[] = [
  { key: "x", label: "X" },
  { key: "y", label: "Y" },
  { key: "w", label: "Width" },
  { key: "h", label: "Height" },
];

// Old projects (and freshly created layers) have no mask. The renderer only
// applies a mask when one is stored *and* enabled, so a missing mask must be
// presented as disabled even though the rest of the defaults (full-frame
// rectangle) are shown for editing. Reporting `enabled: true` here made the
// panel claim a mask was active while the compositor ignored it.
function normalizeMask(mask?: Mask | null): Mask {
  const merged = { ...DEFAULT_MASK, ...(mask ?? {}) };
  const kind = (merged.kind ?? "").trim().toLowerCase();
  return {
    ...merged,
    enabled: mask ? merged.enabled : false,
    kind: MASK_KINDS.some(entry => entry.value === kind) ? kind : "rectangle",
  };
}

// Mask controls only make sense for visual layers.
function supportsMask(layer: Layer): boolean {
  return isVisualLayer(layer);
}

// Empty value means "no transition" and is stored as `null` so older renders
// keep the fast path.
const TRANSITION_KINDS: { value: string; label: string }[] = [
  { value: "", label: "None" },
  { value: "fade", label: "Fade" },
  { value: "dipToBlack", label: "Dip to Black" },
  { value: "wipeLeft", label: "Wipe Left" },
  { value: "wipeRight", label: "Wipe Right" },
  { value: "wipeUp", label: "Wipe Up" },
  { value: "wipeDown", label: "Wipe Down" },
  { value: "iris", label: "Iris" },
];

const DEFAULT_TRANSITION_DURATION = 0.5;
const MIN_TRANSITION_DURATION = 0.05;
const MAX_TRANSITION_DURATION = 5;

// Clip transitions only apply to visual layers, matching the renderer.
function supportsTransition(layer: Layer): boolean {
  return isVisualLayer(layer);
}

// Masks and clip transitions apply to the same visual layer types.
function isVisualLayer(layer: Layer): boolean {
  return (
    layer.layerType === "Video" ||
    layer.layerType === "Image" ||
    layer.layerType === "Text" ||
    layer.layerType === "Shape"
  );
}

const FONT_FAMILIES = [
  "Segoe UI",
  "Arial",
  "Georgia",
  "Verdana",
  "Times New Roman",
  "Courier New",
  "Consolas",
  "Impact",
] as const;

const TEXT_ALIGNS: { value: string; label: string }[] = [
  { value: "left", label: "Left" },
  { value: "center", label: "Center" },
  { value: "right", label: "Right" },
];

function normalizeTextAlign(value?: string | null): string {
  const normalized = (value ?? "").trim().toLowerCase();
  return TEXT_ALIGNS.some(align => align.value === normalized) ? normalized : "center";
}

const DEFAULT_FONT_FAMILY = "Segoe UI";
const DEFAULT_LINE_HEIGHT = 1.2;

/// Width of the fixed track gutter (eye/lock/solo/mute + layer name) at the
/// left of every timeline row. The ruler and clip bodies share the remaining
/// width, so every timeline x coordinate is `TRACK_GUTTER_PX + timeToPx(t)`
/// in the ruler and `timeToPx(t)` inside a clip body. Keep in sync with the
/// `.track-header` width in styles.css.
const TRACK_GUTTER_PX = 196;

// Clip palette modelled on the AbsentMotion timeline: warm amber text
// clips, teal shape clips and dark filmstrip media clips. The `bg` values
// are the flat fallback; `.clip-type-*` classes in styles.css paint the
// striped/filmstrip gradients. All colours are OPENFLOW's own.
const CLIP_COLORS: Record<string, { bg: string; border: string; text: string }> = {
  Video: { bg: "#46617a", border: "#8fb0cc", text: "#eef4fa" },
  Image: { bg: "#54748e", border: "#a8c4dc", text: "#f2f7fb" },
  Text: { bg: "#dda02e", border: "#f2c14e", text: "#2a1d03" },
  Shape: { bg: "#45a892", border: "#7fd1bd", text: "#052e26" },
  Audio: { bg: "#7a5c2e", border: "#d9a44a", text: "#fff3d6" },
  Null: { bg: "#8a4a42", border: "#d98a7a", text: "#fff2f0" },
  Precomp: { bg: "#6a5a8a", border: "#a894cc", text: "#f4efff" },
};

/// Quick-pick tints for colour-coding clips. `null` clears the tag.
const LABEL_COLORS: (string | null)[] = [
  null,
  "#ff6b6b",
  "#ffd166",
  "#06d6a0",
  "#4dabf7",
  "#b197fc",
  "#f783ac",
];

// ─── Helpers ─────────────────────────────────────────────────────────────────
/// Cache key for a layer's waveform: the trim window is part of the key so a
/// source in/out change fetches peaks for the new range.
function waveformKey(layer: Layer): string {
  return `${layer.id}|${(layer.mediaOffset ?? 0).toFixed(3)}|${layer.duration.toFixed(3)}|${clampSpeed(layer.speed ?? 1).toFixed(3)}`;
}

/// Build a symmetric filled waveform outline in a 100x100 viewBox.
function waveformPath(peaks: number[]): string {
  if (peaks.length === 0) return "";
  const top: string[] = [];
  const bottom: string[] = [];
  for (let i = 0; i < peaks.length; i += 1) {
    const x = peaks.length === 1 ? 0 : (i / (peaks.length - 1)) * 100;
    const value = Math.max(0, Math.min(1, peaks[i]));
    const amplitude = Math.sqrt(value) * 46;
    top.push(`${x.toFixed(2)},${(50 - amplitude).toFixed(2)}`);
    bottom.push(`${x.toFixed(2)},${(50 + amplitude).toFixed(2)}`);
  }
  bottom.reverse();
  return `M${top.join(" L")} L${bottom.join(" L")} Z`;
}

function frameToTimecode(frames: number, fps: number): string {
  const safeFps = fps || 30;
  const totalSeconds = frames / safeFps;
  const hrs = Math.floor(totalSeconds / 3600);
  const mins = Math.floor((totalSeconds % 3600) / 60);
  const secs = Math.floor(totalSeconds % 60);
  const fr = Math.floor(frames % safeFps);
  const mm = String(mins).padStart(2, "0");
  const ss = String(secs).padStart(2, "0");
  const ff = String(fr).padStart(2, "0");
  return hrs > 0 ? `${hrs}:${mm}:${ss}:${ff}` : `${mins}:${ss}:${ff}`;
}

function formatFps(fps: number): string {
  return Number.isInteger(fps) ? String(fps) : fps.toFixed(1);
}

function aspectLabel(width: number, height: number): string {
  const gcd = (a: number, b: number): number => (b === 0 ? a : gcd(b, a % b));
  const safeWidth = Math.max(1, Math.round(width));
  const safeHeight = Math.max(1, Math.round(height));
  const divisor = gcd(safeWidth, safeHeight) || 1;
  return `${safeWidth / divisor}:${safeHeight / divisor}`;
}

function round(n: number, digits = 1): string {
  const f = Math.pow(10, digits);
  return String(Math.round(n * f) / f);
}

// Pick the next step from the 1/2/5 sequence at or above `target`. Used by the
// timeline ruler so label spacing grows with the time-per-pixel scale.
function niceRulerStep(target: number): number {
  if (!Number.isFinite(target) || target <= 0) return 1;
  const power = Math.pow(10, Math.floor(Math.log10(target)));
  const normalized = target / power;
  const multiplier = normalized <= 1 ? 1 : normalized <= 2 ? 2 : normalized <= 5 ? 5 : 10;
  return multiplier * power;
}

function formatRulerLabel(seconds: number): string {
  const total = Math.max(0, Math.round(seconds));
  const mins = Math.floor(total / 60);
  const secs = total % 60;
  return `${String(mins).padStart(2, "0")}:${String(secs).padStart(2, "0")}`;
}

function keyframeTimes(layer: Layer): number[] {
  const paramKeys = Object.values(layer.animation.params ?? {}).flat();
  const all = [
    ...layer.animation.position.map(k => k.time),
    ...layer.animation.scale.map(k => k.time),
    ...layer.animation.rotation.map(k => k.time),
    ...layer.animation.opacity.map(k => k.time),
    ...paramKeys.map(k => k.time),
  ];
  return [...new Set(all)].sort((a, b) => a - b);
}

// Keyframes are stored in layer-local seconds (the clock the compositor and
// exporter sample on). The playhead is timeline time, so editing commands go
// through this conversion and markers are drawn back at `startTime + time`.
function localTimeFor(layer: Layer, timelineSeconds: number): number {
  return Math.max(0, timelineSeconds - layer.startTime);
}

/// True when a key event belongs to a text field, so editor shortcuts do not
/// steal typing. Contenteditable covers any future inline text editing too.
function isTypingTarget(target: EventTarget | null): boolean {
  return target instanceof HTMLElement &&
    (target.isContentEditable || target.closest("input, textarea, [contenteditable='true']") !== null);
}

/// File name shown in save/close status messages.
function projectFileLabel(path: string): string {
  return path.split(/[\\/]/).pop() || path;
}

// ─── App ─────────────────────────────────────────────────────────────────────
function App() {
  const [project, setProject] = useState<Project | null>(null);
  const [layers, setLayers] = useState<Layer[]>([]);
  // Composition currently being edited: `null` is the main composition, a
  // string selects one of the project's pre-comps. `layers` always mirrors the
  // active composition so the timeline and properties panel need no changes.
  const [activeCompId, setActiveCompId] = useState<string | null>(null);
  // Parent chain for nested pre-comp editing; the last entry is the comp we
  // return to when leaving the current one.
  const [precompStack, setPrecompStack] = useState<string[]>([]);
  const activeCompIdRef = useRef<string | null>(null);
  // Inline marker renaming: `null` means no chip is being edited.
  const [editingMarkerId, setEditingMarkerId] = useState<string | null>(null);
  const [markerNameDraft, setMarkerNameDraft] = useState("");
  // Escape clears the editor; blur fires while unmounting and must not commit.
  const markerEditCancelRef = useRef(false);
  // Active ruler-marker drag. Moves update the marker locally and one command
  // commits the final time on pointer up, so a drag is a single history step.
  const markerDragRef = useRef<{ id: string; ruler: HTMLElement; time: number; startX: number } | null>(null);
  const [activeTool, setActiveTool] = useState<Tool>("selection");
  const [playing, setPlaying] = useState(false);
  const [currentFrame, setCurrentFrame] = useState(0);
  // Draft preview: renders at half resolution for smoother playback on heavy
  // projects. Persisted across sessions, like the snap toggle.
  const [draftPreview, setDraftPreview] = useState<boolean>(() => {
    try {
      return window.localStorage.getItem("openflow-draft-preview") === "true";
    } catch {
      return false;
    }
  });
  const [selectedLayerIds, setSelectedLayerIds] = useState<string[]>([]);
  // The last clicked layer drives the properties panel, keyframe editor and
  // the "Selected layer" effect scope.
  const [primaryLayerId, setPrimaryLayerId] = useState<string | null>(null);
  const [effectScope, setEffectScope] = useState<EffectScope>("project");
  // Effect browser: search, category filter and favourites.
  const [effectQuery, setEffectQuery] = useState("");
  const [effectCategory, setEffectCategory] = useState("All");
  const [effectFavorites, setEffectFavorites] = useState<string[]>(() => {
    try {
      const raw = localStorage.getItem("openflow.effect-favorites");
      if (!raw) return [];
      const parsed: unknown = JSON.parse(raw);
      return Array.isArray(parsed) ? parsed.filter((v): v is string => typeof v === "string") : [];
    } catch {
      return [];
    }
  });
  const [transform, setTransform] = useState<EvaluatedTransform | null>(null);
  const [projectFilter, setProjectFilter] = useState("");
  const [addMenuOpen, setAddMenuOpen] = useState(false);
  // KeyFlow-style desktop chrome: the project/layers list slides in from the
  // left, the inspector switches between properties and effects, and the
  // preview grid overlay can be toggled from the viewer toolbar.
  const [projectDrawerOpen, setProjectDrawerOpen] = useState(false);
  const [inspectorTab, setInspectorTab] = useState<"props" | "effects">("props");
  const [showGrid, setShowGrid] = useState(true);
  const [fileMenuOpen, setFileMenuOpen] = useState(false);
  const fileMenuRef = useRef<HTMLDivElement | null>(null);
  // Absolute path of the file backing the open project; `null` until the first
  // save, which is when Save opens the save dialog instead of writing directly.
  const [projectFile, setProjectFile] = useState<string | null>(null);
  // The project object as last loaded or saved. Every edit replaces the object,
  // so a different identity means there are unsaved changes.
  const savedProjectRef = useRef<Project | null>(null);
  const [status, setStatus] = useState("");
  const [dragActive, setDragActive] = useState(false);
  // Snapping is persisted across sessions; the guide is the time currently
  // locked onto while a drag or trim is in progress.
  const [snapEnabled, setSnapEnabled] = useState<boolean>(() => {
    try {
      return window.localStorage.getItem("openflow.snap") !== "false";
    } catch {
      return true;
    }
  });
  const [snapGuide, setSnapGuide] = useState<number | null>(null);
  // Timeline zoom and horizontal scroll. `zoom` 1 fits the whole composition;
  // `scrollTime` is the composition second at the left edge of the viewport.
  const [zoom, setZoom] = useState(MIN_ZOOM);
  const [scrollTime, setScrollTime] = useState(0);
  // Content width of the clip viewport, measured in a ResizeObserver.
  const [viewportWidth, setViewportWidth] = useState(0);
  const [autosave, setAutosave] = useState<AutosaveInfo | null>(null);
  // Saved projects shown on the splash workbench.
  const [recentProjects, setRecentProjects] = useState<RecentProject[]>([]);
  const [recentLoading, setRecentLoading] = useState(true);
  const [editingRecentPath, setEditingRecentPath] = useState<string | null>(null);
  const [recentNameDraft, setRecentNameDraft] = useState("");
  const thumbnailRequestsRef = useRef<Set<string>>(new Set());
  const renameCancelRef = useRef(false);
  // Entry removed from the workbench, kept until the user dismisses the undo
  // strip or removes something else.
  const [workbenchUndo, setWorkbenchUndo] = useState<RecentProject | null>(null);
  const [workbenchScanning, setWorkbenchScanning] = useState(false);
  const [missingMedia, setMissingMedia] = useState<MissingMedia[]>([]);
  const [busy, setBusy] = useState(false);
  // New-project creation modal state
  const [showNewProjectModal, setShowNewProjectModal] = useState(false);
  type ProjPreset = "1080p" | "4K" | "vertical" | "square" | "custom";
  const [newProjPreset, setNewProjPreset] = useState<ProjPreset>("1080p");
  const [newProjWidth, setNewProjWidth] = useState("1920");
  const [newProjHeight, setNewProjHeight] = useState("1080");
  const [newProjFps, setNewProjFps] = useState("30");
  const [newProjDuration, setNewProjDuration] = useState("10");
  // Project settings modal state (name + main composition). Numeric fields are
  // drafts so a half-typed value is not clamped back mid-edit.
  const [showProjectSettings, setShowProjectSettings] = useState(false);
  const [settingsName, setSettingsName] = useState("");
  const [settingsWidth, setSettingsWidth] = useState("1920");
  const [settingsHeight, setSettingsHeight] = useState("1080");
  const [settingsFps, setSettingsFps] = useState("30");
  const [settingsDuration, setSettingsDuration] = useState("10");
  const [settingsError, setSettingsError] = useState("");
  // App settings (persisted): appearance + export defaults.
  const [showAppSettings, setShowAppSettings] = useState(false);
  const [themeMode, setThemeMode] = useState<ThemeMode>(readStoredTheme);
  const [resolvedTheme, setResolvedTheme] = useState<"dark" | "light">(() => resolveTheme(readStoredTheme()));
  // Draft text for the source in/out inputs, so a half-typed number is not
  // clamped and rounded back before the user finishes typing.
  const [trimDraft, setTrimDraft] = useState<{
    layerId: string;
    field: "in" | "out";
    value: string;
  } | null>(null);
  // Same idea for the speed input: let the user type "0.5" without the field
  // snapping to a clamped value after the first character.
  const [speedDraft, setSpeedDraft] = useState<{
    layerId: string;
    value: string;
  } | null>(null);
  // Same idea for the transition duration fields: keep the raw text while the
  // user is typing so clearing the field or entering a leading "0" is not
  // clamped back to the minimum on the first keystroke.
  const [transitionDraft, setTransitionDraft] = useState<{
    layerId: string;
    edge: "in" | "out";
    value: string;
  } | null>(null);

  // ── Export / render queue ──────────────────────────────────────────────────
  const [exportOpen, setExportOpen] = useState(false);
  const [exportPath, setExportPath] = useState("");
  // Every export setting persists across sessions, mirroring the snap toggle.
  const [exportScale, setExportScale] = useState(readStoredExportScale);
  const [exportQuality, setExportQuality] = useState<ExportQuality>(readStoredExportQuality);
  const [exportAudio, setExportAudio] = useState(readStoredExportAudio);
  const [exportAudioOnly, setExportAudioOnly] = useState(false);
  // WAV layout for audio-only exports; the MP4 track stays 48 kHz AAC.
  const [exportWavRate, setExportWavRate] = useState<number>(readStoredWavRate);
  const [exportWavBits, setExportWavBits] = useState<16 | 24>(readStoredWavBits);
  // Export the pre-comp currently open instead of the main composition.
  const [exportPrecomp, setExportPrecomp] = useState(false);
  const [exportFps, setExportFps] = useState<ExportFpsChoice>(readStoredExportFps);
  const [exportFpsCustom, setExportFpsCustom] = useState(readStoredExportFpsCustom);
  const [exportCodec, setExportCodec] = useState<ExportCodec>(() =>
    window.localStorage.getItem("openflow.exportCodec") === "hevc" ? "hevc" : "h264"
  );
  const [exportBitrate, setExportBitrate] = useState(
    () => window.localStorage.getItem("openflow.exportBitrate") ?? ""
  );
  // In/out points are session-only on purpose: they are a quick way to mark a
  // slice for the next export, not part of the saved project.
  const [rangeStart, setRangeStart] = useState<number | null>(null);
  const [rangeEnd, setRangeEnd] = useState<number | null>(null);
  // Loop playback over the current In/Out range. Off by default so it cannot
  // surprise anyone expecting playback to run to the end.
  const [loopEnabled, setLoopEnabled] = useState(false);
  const [exportFallback, setExportFallback] = useState("");
  const [exportRunning, setExportRunning] = useState(false);
  const [exportProgress, setExportProgress] = useState<ExportProgress | null>(null);
  const [exportError, setExportError] = useState("");
  const [exportJobs, setExportJobs] = useState<ExportJob[]>([]);
  const exportJobIdRef = useRef(0);

  // Keep ref for fallback, but rendering is now image-based from Rust compositor
  const _canvasRef = useRef<HTMLCanvasElement>(null);
  const frameRef = useRef(0);
  const playingRef = useRef(false);
  // Stereo output peaks for the transport meters. Decay is applied in the
  // frontend because the mixer only reports one peak per audio block.
  const [audioLevel, setAudioLevel] = useState<[number, number]>([0, 0]);
  // Shift-click range origin, the frontend clipboard, and the in-progress
  // timeline drag. The clipboard holds deep copies so later edits do not leak
  // into what will be pasted.
  const selectionAnchorRef = useRef<string | null>(null);
  const clipboardRef = useRef<Layer[]>([]);
  const layerDragRef = useRef<LayerDragState | null>(null);
  const trimDragRef = useRef<TrimDragState | null>(null);
  // Timeline wheel input listens on the body, while widths/geometry come from
  // the clip viewport so the ruler and clips share one pixel scale.
  const timelineBodyRef = useRef<HTMLDivElement | null>(null);
  const timelineViewportRef = useRef<HTMLDivElement | null>(null);
  // Signature of the clips currently decoded by the Rust audio engine.
  const audioSigRef = useRef("");
  // Timestamp of the last playhead scrub-audio request, so fast drags send at
  // most one short burst every ~80 ms.
  const scrubAudioRef = useRef(0);
  // Preview frame cache + request bookkeeping. Declared early so project
  // mutations can invalidate cached/in-flight frames.
  const frameCacheRef = useRef(new Map<string, string>());
  const lastFrameRef = useRef(-1);
  const previewSeqRef = useRef(0);
  const lastRequestMsRef = useRef(0);
  const pendingRenderRef = useRef<number | null>(null);
  // Track whether a compositor render is currently in flight. The RAF loop
  // reads this to back-pressure: no new frame advance while the previous
  // render is still being produced (avoids queue backlog during video playback).
  const renderingRef = useRef(false);
  // Timestamp of the last decode-ahead request so playback does not flood the
  // backend with overlapping prefetch passes.
  const lastPrefetchMsRef = useRef(0);

  const fps = project?.composition.fps ?? 30;
  const activePrecomp =
    project && activeCompId
      ? (project.precomps ?? []).find(precomp => precomp.id === activeCompId) ?? null
      : null;
  const duration = activePrecomp?.duration ?? project?.composition.duration ?? 10;
  const masterVolume = project?.composition.masterVolume ?? 1;
  const durationFrames = Math.max(1, Math.round(duration * fps));
  // Unsaved edits since the last load/save; drives the titlebar dot.
  const dirty = !!project && project !== savedProjectRef.current;

  // Mirror the project in a ref so the long-lived window-close listener sees
  // the latest object without re-registering on every edit.
  const projectRef = useRef<Project | null>(null);
  useEffect(() => {
    projectRef.current = project;
  }, [project]);

  // Ask before the OS closes the window with unsaved work. Tauri's close
  // event is the only hook WebView2 gives us; a browser preview has no Tauri
  // window handle and simply skips the guard.
  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | undefined;
    try {
      const win = getCurrentWindow();
      void win
        .onCloseRequested(event => {
          const p = projectRef.current;
          if (!p || p === savedProjectRef.current) return;
          if (
            !window.confirm(
              `"${p.name}" has unsaved changes. Quit without saving?`,
            )
          ) {
            event.preventDefault();
          }
        })
        .then(stop => {
          if (disposed) stop();
          else unlisten = stop;
        })
        .catch(() => {});
    } catch {
      // Not running inside a Tauri window (e.g. the browser preview harness).
    }
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  // Ask before any action that would replace the open project on disk state.
  const confirmDiscard = useCallback((action: string): boolean => {
    if (!dirty) return true;
    return window.confirm(
      `"${project?.name ?? "Untitled"}" has unsaved changes. ${action} and discard them?`,
    );
  }, [dirty, project]);

  // ── Timeline zoom / horizontal scroll ─────────────────────────────────────
  // Every piece of timeline geometry goes through these helpers so the ruler,
  // clip bars, playhead, keyframe markers and snap guide share one coordinate
  // space. `zoom` 1 maps the whole composition to the clip viewport; larger
  // values shrink the visible window. `scrollTime` is the composition second
  // shown at the left edge.
  // Fall back to a sane width for the first paint, before the ResizeObserver
  // has measured the viewport, so clips never collapse to a few pixels.
  const timelineWidth = viewportWidth > 0 ? viewportWidth : 800;
  // Clips live in the track body to the right of the fixed gutter, so the
  // usable width for time→px mapping excludes it.
  const clipViewportWidth = Math.max(1, timelineWidth - TRACK_GUTTER_PX);
  const pixelsPerSecond = (clipViewportWidth / Math.max(duration, 1e-6)) * zoom;
  const visibleDuration = Math.max(1e-6, duration / zoom);
  const maxScrollTime = Math.max(0, duration - visibleDuration);
  const clampedScrollTime = Math.min(maxScrollTime, Math.max(0, scrollTime));
  const timeToPx = useCallback(
    (time: number) => (time - clampedScrollTime) * pixelsPerSecond,
    [clampedScrollTime, pixelsPerSecond],
  );
  const pxToTime = useCallback(
    (px: number) => clampedScrollTime + px / pixelsPerSecond,
    [clampedScrollTime, pixelsPerSecond],
  );

  // Zoom while keeping the composition time under `anchorPx` pinned to the
  // same screen position.
  const applyZoom = useCallback((nextZoom: number, anchorPx: number) => {
    const clampedZoom = Math.min(MAX_ZOOM, Math.max(MIN_ZOOM, nextZoom));
    if (Math.abs(clampedZoom - zoom) < 1e-6) return;
    // Use the same fallback width as `pixelsPerSecond`; using 1px here made the
    // first wheel-zoom (before the ResizeObserver reports) jump the scrollbar.
    const width = clipViewportWidth;
    const anchorTime = clampedScrollTime + anchorPx / pixelsPerSecond;
    const nextPps = (width / Math.max(duration, 1e-6)) * clampedZoom;
    const nextMaxScroll = Math.max(0, duration - width / nextPps);
    setZoom(clampedZoom);
    setScrollTime(Math.min(nextMaxScroll, Math.max(0, anchorTime - anchorPx / nextPps)));
  }, [duration, timelineWidth, clampedScrollTime, pixelsPerSecond, zoom]);

  const zoomAroundPlayhead = useCallback((nextZoom: number) => {
    const width = viewportWidth > 0 ? Math.max(1, viewportWidth - TRACK_GUTTER_PX) : 1;
    const playheadPx = timeToPx(currentFrame / fps);
    // When the playhead is off-screen, zoom around the viewport centre.
    const anchorPx = playheadPx >= 0 && playheadPx <= width ? playheadPx : width / 2;
    applyZoom(nextZoom, anchorPx);
  }, [viewportWidth, timeToPx, currentFrame, fps, applyZoom]);

  const fitTimeline = useCallback(() => {
    setZoom(MIN_ZOOM);
    setScrollTime(0);
  }, []);

  // Clamp the window when the composition duration or zoom changes, so a
  // shorter project (or fitting) never leaves `scrollTime` past the end.
  useEffect(() => {
    setScrollTime(current => Math.min(maxScrollTime, Math.max(0, current)));
  }, [maxScrollTime]);

  // Measure the clip viewport. `.layer-tracks` owns the vertical scrollbar, so
  // its content width (not the ruler's border-box width) is the true clip area.
  useEffect(() => {
    const el = timelineViewportRef.current;
    if (!el) return;
    const measure = () => setViewportWidth(el.clientWidth);
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    return () => observer.disconnect();
  }, [project?.id]);

  // Wheel over the timeline: Ctrl/Cmd zooms around the pointer, plain wheel or
  // Shift+wheel scrolls horizontally. A native listener is required because
  // React registers `onWheel` as passive and `preventDefault` would be ignored
  // (which would let the page scroll).
  useEffect(() => {
    const el = timelineBodyRef.current;
    if (!el) return;
    const onWheel = (e: WheelEvent) => {
      if (e.ctrlKey || e.metaKey) {
        e.preventDefault();
        const rect = timelineViewportRef.current?.getBoundingClientRect()
          ?? el.getBoundingClientRect();
        const anchorPx = Math.min(
          Math.max(1, viewportWidth - TRACK_GUTTER_PX),
          Math.max(0, e.clientX - rect.left - TRACK_GUTTER_PX),
        );
        applyZoom(zoom * Math.exp(-e.deltaY * 0.002), anchorPx);
        return;
      }
      e.preventDefault();
      const deltaPx = Math.abs(e.deltaX) > Math.abs(e.deltaY) ? e.deltaX : e.deltaY;
      setScrollTime(current =>
        Math.min(maxScrollTime, Math.max(0, current + deltaPx / pixelsPerSecond)));
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, [applyZoom, zoom, viewportWidth, maxScrollTime, pixelsPerSecond]);

  // Auto-follow: while playing, page the window forward when the playhead
  // leaves it (and back to the start when playback loops).
  useEffect(() => {
    if (!playing || viewportWidth <= 0) return;
    const playheadTime = currentFrame / fps;
    if (
      playheadTime < clampedScrollTime ||
      playheadTime >= clampedScrollTime + visibleDuration
    ) {
      const target = playheadTime - visibleDuration * 0.1;
      setScrollTime(Math.min(maxScrollTime, Math.max(0, target)));
    }
  }, [
    playing,
    currentFrame,
    fps,
    viewportWidth,
    clampedScrollTime,
    visibleDuration,
    maxScrollTime,
  ]);

  // + / - zoom around the playhead, 0 fits, matching the typing guard used by
  // the other global editor shortcuts.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (isTypingTarget(e.target)) return;
      if (e.ctrlKey || e.metaKey || e.altKey) return;
      if (e.key === "+" || e.key === "=") {
        e.preventDefault();
        zoomAroundPlayhead(zoom * 1.5);
      } else if (e.key === "-" || e.key === "_") {
        e.preventDefault();
        zoomAroundPlayhead(zoom / 1.5);
      } else if (e.key === "0") {
        e.preventDefault();
        fitTimeline();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [zoom, zoomAroundPlayhead, fitTimeline]);

  const selectedLayer = layers.find(l => l.id === primaryLayerId) ?? null;
  const selectedMask = selectedLayer ? normalizeMask(selectedLayer.mask) : null;
  const activeMask = selectedMask ?? DEFAULT_MASK;
  const transitionIn = selectedLayer?.transitionIn ?? null;
  const transitionOut = selectedLayer?.transitionOut ?? null;
  // Effects list shown by the Effects panel for the active scope. Layer scope
  // follows the primary selection.
  const activeEffects = effectScope === "layer"
    ? (selectedLayer?.effects ?? [])
    : (project?.effects ?? []);
  // Markers belong to the main project timeline; a pre-comp has its own
  // timebase, so both the ruler flags and the chip strip are hidden there.
  const markers = [...(project?.markers ?? [])].sort((a, b) => a.time - b.time);
  // Effect browser filtering: category chip + favourites + free-text search.
  const trimmedEffectQuery = effectQuery.trim().toLowerCase();
  const filteredEffects = EFFECT_LIBRARY.filter(entry => {
    if (effectCategory === "Favourites") {
      if (!effectFavorites.includes(entry.name)) return false;
    } else if (effectCategory !== "All" && entry.category !== effectCategory) {
      return false;
    }
    return !trimmedEffectQuery || entry.name.toLowerCase().includes(trimmedEffectQuery);
  });
  // Source trim window shown in the properties panel. The out point follows
  // the speed: `duration` timeline seconds consume `duration * speed` source
  // seconds.
  const sourceIn = selectedLayer?.mediaOffset ?? 0;
  const sourceOut = Math.min(
    sourceIn + (selectedLayer?.duration ?? 0) * clampSpeed(selectedLayer?.speed ?? 1),
    selectedLayer?.mediaDuration ?? Number.POSITIVE_INFINITY,
  );
  // True when every selected layer already shares one link group; drives the
  // toolbar link toggle (link when false, unlink when true).
  const selectedForLink = layers.filter(layer => selectedLayerIds.includes(layer.id));
  const selectionLinkGroup =
    selectedForLink.length >= 2 &&
    selectedForLink.every(layer => !!layer.linkGroup) &&
    new Set(selectedForLink.map(layer => layer.linkGroup)).size === 1
      ? selectedForLink[0].linkGroup ?? null
      : null;
  const selectionLinked = selectionLinkGroup !== null;
  const selectionHasLink = selectedForLink.some(layer => !!layer.linkGroup);

  // Layer scope only makes sense while at least one layer is selected.
  useEffect(() => {
    if (selectedLayerIds.length === 0 && effectScope === "layer") setEffectScope("project");
  }, [selectedLayerIds, effectScope]);

  frameRef.current = currentFrame;
  playingRef.current = playing;

  // Waveform peaks per layer, keyed by id plus the trim window so a trim
  // change fetches fresh peaks. Requests are de-duplicated with a ref.
  const [waveforms, setWaveforms] = useState<Record<string, number[]>>({});
  const waveformRequestsRef = useRef(new Set<string>());

  // Audio layers, plus the audio track of video layers, feed the preview mixer.
  // Pre-comps are flattened onto the active composition's timeline first so
  // nested audio plays in preview exactly as it does in export. Muted layers
  // still produce a clip (with zero gain) so the gain list stays aligned with
  // the last audio_sync order.
  const buildAudioClips = useCallback((override?: {
    id: string;
    volume?: number;
    muted?: boolean;
    speed?: number;
    duration?: number;
  }): AudioClipSpec[] => {
    const clips: AudioClipSpec[] = [];
    const flat: FlatAudio[] = [];
    if (project) {
      flattenAudioLayers(
        project,
        layers,
        0,
        1,
        1,
        0,
        Number.POSITIVE_INFINITY,
        flat,
      );
    }
    // Solo is contextual: as soon as one audible layer is soloed, every
    // non-soloed layer is mixed at zero gain. Flattened media layers already
    // exclude hidden/disabled containers.
    const anySolo = flat.some(entry => !!entry.layer.solo);
    const master = Math.max(0, Math.min(4, masterVolume));
    for (const entry of flat) {
      const layer = entry.layer;
      const volume = override?.id === layer.id && override.volume !== undefined
        ? override.volume
        : layer.volume ?? 1;
      const muted = override?.id === layer.id && override.muted !== undefined
        ? override.muted
        : layer.muted ?? false;
      const soloed = !anySolo || !!layer.solo;
      const layerSpeed = override?.id === layer.id && override.speed !== undefined
        ? override.speed
        : clampSpeed(layer.speed ?? 1);
      const layerDuration = override?.id === layer.id && override.duration !== undefined
        ? override.duration
        : layer.duration;
      clips.push({
        path: entry.path,
        start: entry.start,
        // Nested clips occupy `layer.duration / containerScale` seconds of the
        // active composition's timeline, and consume source at the product of
        // the container and clip speeds.
        duration: layerDuration / entry.containerScale,
        offset: layer.mediaOffset ?? 0,
        gain:
          muted || !soloed
            ? 0
            : Math.max(0, Math.min(4, volume)) * entry.gainScale * master,
        speed: entry.containerScale * layerSpeed,
        sourceDuration: layer.mediaDuration ?? null,
        fadeIn: Math.max(0, layer.fadeIn ?? 0),
        fadeOut: Math.max(0, layer.fadeOut ?? 0),
        pan: Math.max(-1, Math.min(1, layer.pan ?? 0)),
        volumeKeys: (layer.animation?.params?.volume ?? []).map(k => ({
          time: k.time,
          value: k.value,
        })),
      });
    }
    return clips;
  }, [project, layers, masterVolume]);

  // Apply volume/mute/fade/pan changes to the running mixer without
  // re-decoding. `audio_params` keeps the decoded samples and updates the
  // per-clip coefficients, so live edits stay click-free.
  const sendAudioGains = useCallback((override?: {
    id: string;
    volume?: number;
    muted?: boolean;
  }) => {
    if (!playingRef.current) return;
    const params = buildAudioClips(override).map(clip => ({
      gain: clip.gain,
      fadeIn: clip.fadeIn,
      fadeOut: clip.fadeOut,
      pan: clip.pan,
      volumeKeys: clip.volumeKeys ?? [],
    }));
    invoke("audio_params", { params }).catch(() => {});
  }, [buildAudioClips]);

  // Solo, mute, volume and master changes all change the gain list. Re-send it
  // while playing so the running mixer follows without a re-decode.
  useEffect(() => {
    if (!playingRef.current) return;
    const params = buildAudioClips().map(clip => ({
      gain: clip.gain,
      fadeIn: clip.fadeIn,
      fadeOut: clip.fadeOut,
      pan: clip.pan,
      volumeKeys: clip.volumeKeys ?? [],
    }));
    invoke("audio_params", { params }).catch(() => {});
  }, [buildAudioClips]);

  // Fetch waveform peaks for every media layer. The backend caches per trim
  // window, and a layer without a decodable audio track is silently skipped.
  useEffect(() => {
    for (const layer of layers) {
      if (layer.layerType !== "Audio" && layer.layerType !== "Video") continue;
      if (!layer.mediaPath) continue;
      const key = waveformKey(layer);
      if (waveformRequestsRef.current.has(key)) continue;
      waveformRequestsRef.current.add(key);
      invoke<number[]>("layer_waveform", { layerId: layer.id, buckets: 240 })
        .then(peaks => {
          setWaveforms(prev => ({ ...prev, [key]: peaks }));
        })
        .catch(() => {
          /* no audio track in this file */
        });
    }
  }, [layers]);

  // Keep the mixer paused whenever the transport is not playing (project load,
  // modal close, etc.). Starting playback is handled in `togglePlay`.
  useEffect(() => {
    if (!playing) invoke("audio_pause").catch(() => {});
  }, [playing]);

  const flashStatus = useCallback((message: string) => {
    setStatus(message);
    window.setTimeout(() => setStatus(""), 2200);
  }, []);

  const toggleSnap = useCallback(() => {
    setSnapEnabled(prev => {
      const next = !prev;
      try {
        window.localStorage.setItem("openflow.snap", String(next));
      } catch {
        // Storage can be unavailable in private/embedded contexts; snapping
        // still works for this session.
      }
      return next;
    });
    setSnapGuide(null);
  }, []);

  // ── Data sync ──────────────────────────────────────────────────────────────
  // Drop cached/in-flight preview frames so the next render reflects an edit.
  const invalidatePreview = useCallback(() => {
    frameCacheRef.current.clear();
    lastFrameRef.current = -1;
    previewSeqRef.current += 1;
  }, []);

  // ── Preview quality ─────────────────────────────────────────────────────────
  // Draft mode halves the preview render resolution (640→320 while playing,
  // 960→480 paused) to keep playback smooth on heavy compositions. Fit/zoom
  // display scaling is unaffected — the smaller image is stretched the same way.
  const toggleDraftPreview = useCallback(() => {
    setDraftPreview(prev => {
      const next = !prev;
      try {
        window.localStorage.setItem("openflow-draft-preview", String(next));
      } catch {
        // Storage can be unavailable in private/embedded contexts; draft
        // quality still works for this session.
      }
      return next;
    });
    invalidatePreview();
  }, [invalidatePreview]);

  // Apply a layer-list transform to the active composition (main or pre-comp).
  const patchActiveLayers = useCallback(
    (p: Project, patch: (layers: Layer[]) => Layer[]): Project => {
      const compId = activeCompIdRef.current;
      if (!compId) return { ...p, layers: patch(p.layers) };
      return {
        ...p,
        precomps: (p.precomps ?? []).map(precomp =>
          precomp.id === compId ? { ...precomp, layers: patch(precomp.layers) } : precomp
        ),
      };
    },
    [],
  );

  // Replace one layer in both copies of the project state.
  const replaceLayer = useCallback((updated: Layer) => {
    setLayers(prev => prev.map(l => (l.id === updated.id ? updated : l)));
    setProject(p => (p ? patchActiveLayers(p, ls => ls.map(l => (l.id === updated.id ? updated : l))) : p));
  }, [patchActiveLayers]);

  const applyProject = useCallback((p: Project) => {
    const compId = activeCompIdRef.current;
    // A pre-comp may have been removed by explode/undo while it was open.
    const keepComp = !!compId && (p.precomps ?? []).some(precomp => precomp.id === compId);
    if (compId && !keepComp) {
      activeCompIdRef.current = null;
      setActiveCompId(null);
    }
    setProject(p);
    setLayers(layersForComp(p, keepComp ? compId : null));
    // Keep the playhead inside the composition that is on screen: it may have
    // shrunk (project settings, undo) while the playhead was parked past the
    // new end. While playing, the RAF loop wraps on its own.
    const activeDuration = keepComp
      ? (p.precomps ?? []).find(precomp => precomp.id === compId)?.duration ??
        p.composition.duration
      : p.composition.duration;
    const lastFrame = Math.max(0, Math.round(activeDuration * p.composition.fps) - 1);
    setCurrentFrame(frame => Math.min(frame, lastFrame));
    // The project changed: cached frames and in-flight renders are stale.
    invalidatePreview();
    audioSigRef.current = "";
  }, [invalidatePreview]);

  // Keep the ref used by async callbacks in step with the active composition.
  useEffect(() => {
    activeCompIdRef.current = activeCompId;
  }, [activeCompId]);

  // Move the selection one step in z-order (later in the list renders on top).
  const moveLayerOrder = useCallback(async (direction: -1 | 1) => {
    if (!selectedLayer) return;
    if (selectedLayer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    try {
      const p = await invoke<Project>("move_layer_order", {
        layerId: selectedLayer.id,
        direction,
      });
      applyProject(p);
      flashStatus(direction > 0 ? "Layer moved forward" : "Layer moved backward");
    } catch (e) {
      console.error(e);
      flashStatus("Could not reorder layers");
    }
  }, [selectedLayer, applyProject, flashStatus]);

  const refreshMissing = useCallback(async () => {
    try {
      const missing = await invoke<MissingMedia[]>("missing_media");
      setMissingMedia(missing);
      return missing;
    } catch (e) {
      console.error(e);
      setMissingMedia([]);
      return [];
    }
  }, []);

  const refresh = useCallback(async () => {
    const p = await invoke<Project | null>("get_project");
    if (p) applyProject(p);
    await refreshMissing();
    return p;
  }, [applyProject, refreshMissing]);

  // ── Selection ──────────────────────────────────────────────────────────────
  const applyLayerSelection = useCallback((
    ids: string[],
    primary: string | null,
    anchor: string | null = primary,
  ) => {
    setSelectedLayerIds(ids);
    setPrimaryLayerId(primary);
    selectionAnchorRef.current = anchor;
    if (ids.length === 0) setTransform(null);
  }, []);

  // Expand ids with every unlocked layer that shares a group id with one of
  // them, so grouped clips select and move together.
  const expandGroupedIds = useCallback((ids: string[]): string[] => {
    const groups = new Set<string>();
    for (const id of ids) {
      const layer = layers.find(candidate => candidate.id === id);
      if (layer?.groupId) groups.add(layer.groupId);
    }
    if (groups.size === 0) return ids;
    const expanded = [...ids];
    const seen = new Set(ids);
    for (const layer of layers) {
      if (
        layer.groupId &&
        groups.has(layer.groupId) &&
        !layer.locked &&
        !seen.has(layer.id)
      ) {
        seen.add(layer.id);
        expanded.push(layer.id);
      }
    }
    return expanded;
  }, [layers]);

  // Resolve a click against the current selection. `order` is the layer order
  // as displayed (top first), so shift ranges match what the user sees.
  const resolveLayerSelection = useCallback((
    layerId: string,
    mods: SelectionMods,
    order: string[],
  ): LayerSelection => {
    const additive = mods.ctrlKey || mods.metaKey;
    if (mods.shiftKey && !additive) {
      const anchor = selectionAnchorRef.current;
      if (anchor && selectedLayerIds.includes(anchor)) {
        const from = order.indexOf(anchor);
        const to = order.indexOf(layerId);
        if (from >= 0 && to >= 0) {
          const lo = Math.min(from, to);
          const hi = Math.max(from, to);
          return { ids: order.slice(lo, hi + 1), primary: layerId, anchor };
        }
      }
      return { ids: [layerId], primary: layerId, anchor: layerId };
    }
    if (additive) {
      const ids = selectedLayerIds.includes(layerId)
        ? selectedLayerIds.filter(id => id !== layerId)
        : [...selectedLayerIds, layerId];
      const primary = ids.length === 0
        ? null
        : ids.includes(layerId)
          ? layerId
          : ids[ids.length - 1];
      return { ids, primary, anchor: layerId };
    }
    return { ids: [layerId], primary: layerId, anchor: layerId };
  }, [selectedLayerIds]);

  const selectLayer = useCallback((
    layerId: string,
    mods: SelectionMods,
    order: string[],
  ) => {
    const next = resolveLayerSelection(layerId, mods, order);
    const plain = !mods.shiftKey && !mods.ctrlKey && !mods.metaKey;
    const ids = plain ? expandGroupedIds(next.ids) : next.ids;
    applyLayerSelection(ids, next.primary, next.anchor);
  }, [resolveLayerSelection, expandGroupedIds, applyLayerSelection]);

  const clearLayerSelection = useCallback(() => {
    applyLayerSelection([], null, null);
  }, [applyLayerSelection]);

  // Drop ids that vanished from the project (delete, undo, project load) and
  // keep the primary layer pointing at a layer that still exists.
  useEffect(() => {
    const valid = new Set(layers.map(layer => layer.id));
    const nextIds = selectedLayerIds.filter(id => valid.has(id));
    if (nextIds.length !== selectedLayerIds.length) {
      setSelectedLayerIds(nextIds);
    }
    const nextPrimary =
      primaryLayerId && nextIds.includes(primaryLayerId)
        ? primaryLayerId
        : nextIds.length > 0
          ? nextIds[nextIds.length - 1]
          : null;
    if (nextPrimary !== primaryLayerId) {
      setPrimaryLayerId(nextPrimary);
    }
    if (nextIds.length === 0) {
      selectionAnchorRef.current = null;
    }
  }, [layers, selectedLayerIds, primaryLayerId]);

  // Look for a recovery file left behind by a previous session.
  useEffect(() => {
    invoke<AutosaveInfo | null>("autosave_info")
      .then(info => { if (info) setAutosave(info); })
      .catch(console.error);
  }, []);

  const restoreAutosave = useCallback(async () => {
    setBusy(true);
    try {
      const p = await invoke<Project>("restore_autosave");
      applyProject(p);
      await refreshMissing();
      // The recovered project has no file on disk yet; treat it as the clean
      // baseline and let the first Save pick a location.
      savedProjectRef.current = p;
      setProjectFile(null);
      setAutosave(null);
      setCurrentFrame(0);
      applyLayerSelection(p.layers[0]?.id ? [p.layers[0].id] : [], p.layers[0]?.id ?? null);
      flashStatus(`Recovered ${p.name}`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not recover the autosave");
    } finally {
      setBusy(false);
    }
  }, [applyProject, applyLayerSelection, flashStatus, refreshMissing]);

  // -- Workbench (splash recent projects) ------------------------------------
  const refreshRecent = useCallback(async () => {
    try {
      const list = await invoke<RecentProject[]>("list_recent_projects");
      setRecentProjects(list);
      setRecentLoading(false);
      // Thumbnails render lazily, one at a time: show the list first, then fill
      // in the cards without a burst of compositor work.
      void (async () => {
        for (const entry of list) {
          if (entry.thumbnail || thumbnailRequestsRef.current.has(entry.path)) continue;
          thumbnailRequestsRef.current.add(entry.path);
          try {
            const data = await invoke<string>("project_thumbnail", { path: entry.path });
            setRecentProjects(current =>
              current.map(item =>
                item.path === entry.path ? { ...item, thumbnail: data } : item,
              ),
            );
          } catch (e) {
            console.error(e);
          } finally {
            thumbnailRequestsRef.current.delete(entry.path);
          }
        }
      })();
    } catch (e) {
      console.error(e);
      setRecentLoading(false);
    }
  }, []);

  const openProjectPath = useCallback(async (path: string): Promise<boolean> => {
    if (!confirmDiscard("Open another project")) return false;
    setBusy(true);
    try {
      const p = await invoke<Project>("load_project", { path });
      applyProject(p);
      await refreshMissing();
      savedProjectRef.current = p;
      setProjectFile(path);
      setCurrentFrame(0);
      setPlaying(false);
      const initial = p.layers.length > 1 ? p.layers[1].id : p.layers[0]?.id ?? null;
      applyLayerSelection(initial ? [initial] : [], initial);
      setAutosave(null);
      invoke("clear_autosave").catch(() => {});
      flashStatus(`Opened ${p.name}`);
      return true;
    } catch (e) {
      console.error(e);
      flashStatus("Could not open the project");
      return false;
    } finally {
      setBusy(false);
    }
  }, [applyProject, applyLayerSelection, flashStatus, refreshMissing, confirmDiscard]);

  const openRecent = useCallback(async (entry: RecentProject) => {
    await openProjectPath(entry.path);
  }, [openProjectPath]);

  const revealRecent = useCallback(async (entry: RecentProject) => {
    try {
      await invoke("reveal_project", { path: entry.path });
    } catch (e) {
      console.error(e);
      flashStatus("Could not show the project in Explorer");
    }
  }, [flashStatus]);

  const removeRecent = useCallback(async (entry: RecentProject) => {
    const confirmed = window.confirm(
      `Remove "${entry.name}" from the workbench? The project file is not deleted.`,
    );
    if (!confirmed) return;
    try {
      const list = await invoke<RecentProject[]>("remove_recent_project", { path: entry.path });
      setRecentProjects(list);
      setWorkbenchUndo(entry);
      if (editingRecentPath === entry.path) setEditingRecentPath(null);
      flashStatus(`Removed ${entry.name} from the workbench`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not remove the project");
    }
  }, [editingRecentPath, flashStatus]);

  const undoRemoveRecent = useCallback(async () => {
    const entry = workbenchUndo;
    if (!entry) return;
    try {
      const list = await invoke<RecentProject[]>("restore_recent_project", { path: entry.path });
      setRecentProjects(list);
      setWorkbenchUndo(null);
      flashStatus(`${entry.name} is back on the workbench`);
      // Pull the thumbnail again: the restored entry has none cached.
      void refreshRecent();
    } catch (e) {
      console.error(e);
      flashStatus("Could not restore the project");
    }
  }, [workbenchUndo, refreshRecent, flashStatus]);

  // Add every .ofproj in a folder the user picks. The files stay in place, so
  // this is a bulk version of "open once" rather than an import/copy.
  const addRecentFolder = useCallback(async () => {
    try {
      const folder = await invoke<string | null>("choose_folder", {
        title: "Add a folder of OPENFLOW projects",
      });
      if (!folder) return;
      setWorkbenchScanning(true);
      const list = await invoke<RecentProject[]>("import_recent_folder", { folder });
      setRecentProjects(list);
      setWorkbenchUndo(null);
      const added = Math.max(0, list.length - recentProjects.length);
      const name = folder.split(/[\\/]/).filter(Boolean).pop() ?? folder;
      flashStatus(
        added > 0
          ? `Added ${added} project${added === 1 ? "" : "s"} from ${name}`
          : `Rescanned ${name}`,
      );
      void refreshRecent();
    } catch (e) {
      console.error(e);
      flashStatus(String(e));
    } finally {
      setWorkbenchScanning(false);
    }
  }, [recentProjects.length, refreshRecent, flashStatus]);

  const beginRenameRecent = useCallback((entry: RecentProject) => {
    renameCancelRef.current = false;
    setRecentNameDraft(entry.name);
    setEditingRecentPath(entry.path);
  }, []);

  const cancelRenameRecent = useCallback(() => {
    renameCancelRef.current = true;
    setEditingRecentPath(null);
  }, []);

  const commitRenameRecent = useCallback(async () => {
    if (renameCancelRef.current) {
      renameCancelRef.current = false;
      return;
    }
    const path = editingRecentPath;
    if (!path) return;
    const name = recentNameDraft.trim();
    const existing = recentProjects.find(entry => entry.path === path)?.name;
    setEditingRecentPath(null);
    if (!name || name === existing) return;
    try {
      const list = await invoke<RecentProject[]>("rename_recent_project", { path, name });
      setRecentProjects(list);
      flashStatus(`Renamed to ${name}`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not rename the project");
    }
  }, [editingRecentPath, recentNameDraft, recentProjects, flashStatus]);

  // Load the workbench when the splash screen mounts.
  useEffect(() => {
    void refreshRecent();
  }, [refreshRecent]);

  // Dismiss the File menu on an outside click or Escape.
  useEffect(() => {
    if (!fileMenuOpen) return;
    const onMouseDown = (event: MouseEvent) => {
      if (
        fileMenuRef.current &&
        event.target instanceof Node &&
        !fileMenuRef.current.contains(event.target)
      ) {
        setFileMenuOpen(false);
      }
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setFileMenuOpen(false);
    };
    document.addEventListener("mousedown", onMouseDown);
    document.addEventListener("keydown", onKeyDown);
    return () => {
      document.removeEventListener("mousedown", onMouseDown);
      document.removeEventListener("keydown", onKeyDown);
    };
  }, [fileMenuOpen]);

  // Persist an autosave shortly after the project stops changing.
  const autosaveTimer = useRef<number | null>(null);
  useEffect(() => {
    if (!project) return;
    if (autosaveTimer.current !== null) window.clearTimeout(autosaveTimer.current);
    autosaveTimer.current = window.setTimeout(() => {
      autosaveTimer.current = null;
      invoke("autosave").catch(console.error);
    }, 2500);
    return () => {
      if (autosaveTimer.current !== null) {
        window.clearTimeout(autosaveTimer.current);
        autosaveTimer.current = null;
      }
    };
  }, [project]);

  // Preset definitions: label, resolution, default fps options
  const PRESETS: { key: ProjPreset; label: string; w: number; h: number }[] = [
    { key: "1080p", label: "1080p HD", w: 1920, h: 1080 },
    { key: "4K", label: "4K UHD", w: 3840, h: 2160 },
    { key: "vertical", label: "Vertical (9:16)", w: 1080, h: 1920 },
    { key: "square", label: "Square (1:1)", w: 1920, h: 1920 },
    { key: "custom", label: "Custom", w: 1920, h: 1080 },
  ];
  const FPS_OPTIONS = [24, 30, 60, 120, 240];

  // Seed the settings drafts from the current project. Only the main
  // composition is editable here; pre-comps are edited by entering them and
  // using the composition panel, which is why the header button is disabled
  // while a pre-comp is active.
  // ?? App settings: theme + Escape to close ?????????????????????????????????
  useEffect(() => {
    document.documentElement.dataset.theme = resolvedTheme;
  }, [resolvedTheme]);

  useEffect(() => {
    if (themeMode !== "system") {
      setResolvedTheme(themeMode);
      return;
    }
    const media = window.matchMedia("(prefers-color-scheme: light)");
    const apply = () => setResolvedTheme(media.matches ? "light" : "dark");
    apply();
    media.addEventListener("change", apply);
    return () => media.removeEventListener("change", apply);
  }, [themeMode]);

  useEffect(() => {
    if (!showAppSettings) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      setShowAppSettings(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [showAppSettings]);

  const openAppSettings = useCallback(() => {
    setFileMenuOpen(false);
    setShowAppSettings(true);
  }, []);

  const chooseTheme = useCallback((mode: ThemeMode) => {
    setThemeMode(mode);
    window.localStorage.setItem(THEME_KEY, mode);
    setResolvedTheme(resolveTheme(mode));
  }, []);

  const resetAppSettings = useCallback(() => {
    for (const key of SETTINGS_KEYS) window.localStorage.removeItem(key);
    setThemeMode("dark");
    setResolvedTheme("dark");
    setExportScale(1);
    setExportQuality("balanced");
    setExportAudio(true);
    setExportFps("project");
    setExportFpsCustom("");
    setExportCodec("h264");
    setExportBitrate("");
    setExportWavRate(48000);
    setExportWavBits(16);
    setSnapEnabled(true);
    setDraftPreview(false);
    flashStatus("Settings reset to defaults");
  }, [flashStatus]);

  const openProjectSettings = useCallback(() => {
    if (!project) return;
    const composition = project.composition;
    setSettingsName(project.name);
    setSettingsWidth(String(composition.width));
    setSettingsHeight(String(composition.height));
    setSettingsFps(String(composition.fps));
    setSettingsDuration(String(composition.duration));
    setSettingsError("");
    setShowProjectSettings(true);
  }, [project]);

  // Escape closes the settings modal without reaching the editor shortcuts.
  useEffect(() => {
    if (!showProjectSettings) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      setShowProjectSettings(false);
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [showProjectSettings]);

  // Validate locally so invalid input never reaches the backend, then apply the
  // updated project. The composition panel and titlebar read from `project`, so
  // `applyProject` is all that is needed to refresh them.
  const applyProjectSettings = useCallback(async () => {
    if (!project) return;
    const name = settingsName.trim();
    const width = Number(settingsWidth);
    const height = Number(settingsHeight);
    const fps = Number(settingsFps);
    const duration = Number(settingsDuration);
    if (!name) {
      setSettingsError("Project name cannot be empty.");
      return;
    }
    if (name.length > 80) {
      setSettingsError("Project name must be 80 characters or fewer.");
      return;
    }
    if (!Number.isFinite(width) || width < 16 || width > 7680) {
      setSettingsError("Width must be a number between 16 and 7680.");
      return;
    }
    if (!Number.isFinite(height) || height < 16 || height > 4320) {
      setSettingsError("Height must be a number between 16 and 4320.");
      return;
    }
    if (!Number.isFinite(fps) || fps < 1 || fps > 240) {
      setSettingsError("Frame rate must be a number between 1 and 240.");
      return;
    }
    if (!Number.isFinite(duration) || duration < 0.5 || duration > 9999) {
      setSettingsError("Duration must be a number between 0.5 and 9999 seconds.");
      return;
    }
    setSettingsError("");
    try {
      const updated = await invoke<Project>("update_composition", {
        name,
        width: Math.round(width),
        height: Math.round(height),
        fps: Math.round(fps),
        duration,
      });
      // The playhead is stored as a frame index, so carry the current time
      // across an fps change instead of keeping the index (which would make
      // the playhead jump to a different moment in the composition).
      const timeBefore = currentFrame / project.composition.fps;
      applyProject(updated);
      const lastFrame = Math.max(
        0,
        Math.round(updated.composition.duration * updated.composition.fps) - 1,
      );
      setCurrentFrame(
        Math.min(Math.round(timeBefore * updated.composition.fps), lastFrame),
      );
      setShowProjectSettings(false);
      flashStatus("Updated project settings");
    } catch (e) {
      console.error(e);
      setSettingsError(e instanceof Error ? e.message : String(e));
    }
  }, [
    project,
    settingsName,
    settingsWidth,
    settingsHeight,
    settingsFps,
    settingsDuration,
    currentFrame,
    applyProject,
    flashStatus,
  ]);

  const createProject = useCallback(async () => {
    setBusy(true);
    try {
      const preset = PRESETS.find(p => p.key === newProjPreset)!;
      const w = newProjPreset === "custom"
        ? parseInt(newProjWidth, 10) || preset.w
        : preset.w;
      const h = newProjPreset === "custom"
        ? parseInt(newProjHeight, 10) || preset.h
        : preset.h;
      const fps = parseFloat(newProjFps) || 30;
      const dur = parseFloat(newProjDuration) || 10;
      const p = await invoke<Project>("new_project", {
        name: "Untitled",
        width: w,
        height: h,
        fps,
        duration: dur,
      });
      applyProject(p);
      // A brand-new project has never been written to disk.
      savedProjectRef.current = p;
      setProjectFile(null);
      await refreshMissing();
      setCurrentFrame(0);
      setPlaying(false);
      const initial = p.layers.length > 1 ? p.layers[1].id : p.layers[0]?.id ?? null;
      applyLayerSelection(initial ? [initial] : [], initial);
      setShowNewProjectModal(false);
      // A fresh project supersedes any previous recovery file.
      setAutosave(null);
      invoke("clear_autosave").catch(() => {});
    } catch (e) {
      console.error(e);
      flashStatus("Could not create project");
    } finally {
      setBusy(false);
    }
  }, [applyProject, applyLayerSelection, flashStatus, newProjPreset, newProjWidth, newProjHeight, newProjFps, newProjDuration, refreshMissing]);

  // Ask before replacing a project that has unsaved edits with a blank one.
  const requestNewProject = useCallback(() => {
    if (project && project !== savedProjectRef.current) {
      const confirmed = window.confirm(
        `"${project.name}" has unsaved changes. Create a new project and discard them?`,
      );
      if (!confirmed) return;
    }
    setShowNewProjectModal(true);
  }, [project]);

  // Write the open project to `path`; shared by Save (when a file is known) and
  // Save As (after the save dialog).
  const writeProject = useCallback(async (path: string): Promise<boolean> => {
    if (!project) return false;
    try {
      const savedPath = await invoke<string>("save_project", { path });
      // The saved object is the clean baseline; later edits replace it.
      savedProjectRef.current = project;
      setProjectFile(savedPath);
      flashStatus(`Saved ${projectFileLabel(savedPath)}`);
      void refreshRecent();
      return true;
    } catch (e) {
      console.error(e);
      // Keep the file association so a retry targets the same path.
      flashStatus("Save failed");
      return false;
    }
  }, [project, flashStatus, refreshRecent]);

  const saveProjectAs = useCallback(async (): Promise<boolean> => {
    if (!project) return false;
    try {
      const name = `${(project.name || "openflow").replace(/[\\/:*?"<>|]/g, "_")}.ofproj`;
      const path = await invoke<string | null>("choose_project_path", {
        kind: "save",
        defaultName: name,
      });
      if (!path) return false;
      return await writeProject(path);
    } catch (e) {
      console.error(e);
      flashStatus("Save failed");
      return false;
    }
  }, [project, writeProject, flashStatus]);

  const saveProject = useCallback(async (): Promise<boolean> => {
    if (!project) return false;
    // First save: there is no file yet, so pick one through the save dialog.
    if (!projectFile) return saveProjectAs();
    return writeProject(projectFile);
  }, [project, projectFile, saveProjectAs, writeProject]);

  // Close the project and go back to the splash. Rust clears the project,
  // timeline, history, preview cache and recovery file before the frontend
  // drops every piece of state tied to the old project.
  const closeProject = useCallback(async () => {
    if (!project) return;
    if (project !== savedProjectRef.current) {
      const confirmed = window.confirm(
        `Close "${project.name}" without saving? Unsaved changes will be lost.`,
      );
      if (!confirmed) return;
    }
    try {
      await invoke("close_project");
    } catch (e) {
      console.error(e);
      flashStatus("Could not close the project");
      return;
    }
    setPlaying(false);
    setCurrentFrame(0);
    setActiveCompId(null);
    activeCompIdRef.current = null;
    setPrecompStack([]);
    setProject(null);
    setLayers([]);
    applyLayerSelection([], null, null);
    setTransform(null);
    setProjectFile(null);
    savedProjectRef.current = null;
    setAutosave(null);
    setMissingMedia([]);
    setFileMenuOpen(false);
    setShowNewProjectModal(false);
    setStatus("");
    selectionAnchorRef.current = null;
    clipboardRef.current = [];
    layerDragRef.current = null;
    trimDragRef.current = null;
    invalidatePreview();
    void refreshRecent();
  }, [project, applyLayerSelection, flashStatus, invalidatePreview, refreshRecent]);

  const openProject = useCallback(async () => {
    if (!confirmDiscard("Open another project")) return;
    setBusy(true);
    try {
      const path = await invoke<string | null>("choose_project_path", { kind: "open" });
      if (!path) return;
      const p = await invoke<Project>("load_project", { path });
      applyProject(p);
      await refreshMissing();
      savedProjectRef.current = p;
      setProjectFile(path);
      setCurrentFrame(0);
      setPlaying(false);
      applyLayerSelection(p.layers[0]?.id ? [p.layers[0].id] : [], p.layers[0]?.id ?? null);
      // The opened project replaces any recovery data from the old one.
      setAutosave(null);
      invoke("clear_autosave").catch(() => {});
      flashStatus(`Opened ${p.name}`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not open the project");
    } finally {
      setBusy(false);
    }
  }, [applyProject, applyLayerSelection, flashStatus, refreshMissing, confirmDiscard]);

  // ── Media relinking ────────────────────────────────────────────────────────
  const relinkMissing = useCallback(async (entry: MissingMedia) => {
    try {
      const newPath = await invoke<string | null>("choose_media_path");
      if (!newPath) return;
      await invoke<Project>("relink_media", {
        layerId: entry.layerId,
        newPath,
      });
      await refresh();
      invalidatePreview();
      flashStatus(`Relinked ${entry.name}`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not relink media");
    }
  }, [refresh, invalidatePreview, flashStatus]);

  const searchMissingFolder = useCallback(async () => {
    try {
      const folder = await invoke<string | null>("choose_folder", {
        title: "Search Folder for Missing Media",
      });
      if (!folder) return;
      const report = await invoke<RelinkReport>("relink_folder", { folder });
      await refresh();
      invalidatePreview();
      if (report.matched === 0) {
        flashStatus("No matching media found");
      } else if (report.remaining > 0) {
        flashStatus(`Relinked ${report.matched} file(s), ${report.remaining} still missing`);
      } else {
        flashStatus(`Relinked ${report.matched} file(s)`);
      }
    } catch (e) {
      console.error(e);
      flashStatus("Folder search failed");
    }
  }, [refresh, invalidatePreview, flashStatus]);

  // ── History ────────────────────────────────────────────────────────────────
  const applyHistory = useCallback(async (direction: "undo" | "redo") => {
    try {
      const changed = await invoke<boolean>(direction);
      if (!changed) {
        flashStatus(direction === "undo" ? "Nothing to undo" : "Nothing to redo");
        return;
      }
      const p = await refresh();
      if (p) {
        // The restored project may no longer contain the selected layers.
        const valid = new Set(p.layers.map(layer => layer.id));
        setSelectedLayerIds(prev => {
          const next = prev.filter(id => valid.has(id));
          return next.length === prev.length ? prev : next;
        });
        setPrimaryLayerId(prev => (prev && valid.has(prev) ? prev : null));
      }
      flashStatus(direction === "undo" ? "Undo" : "Redo");
    } catch (e) {
      console.error(e);
    }
  }, [refresh, flashStatus]);

  // ── Playback ───────────────────────────────────────────────────────────────
  const togglePlay = useCallback(async () => {
    if (!project) return;
    const next = !playingRef.current;
    try {
      setPlaying(next);
      await invoke("set_playing", { playing: next });
      if (next) {
        const clips = buildAudioClips();
        // Gain is deliberately excluded: a volume change must not force a
        // re-decode of every clip.
        const sig = JSON.stringify(clips.map(c => [c.path, c.start, c.duration, c.offset, c.speed]));
        if (sig !== audioSigRef.current) {
          await invoke("audio_sync", { clips });
          audioSigRef.current = sig;
        } else {
          await invoke("audio_params", {
            params: clips.map(c => ({
              gain: c.gain,
              fadeIn: c.fadeIn,
              fadeOut: c.fadeOut,
              pan: c.pan,
              volumeKeys: c.volumeKeys ?? [],
            })),
          });
        }
        // The user may have paused or scrubbed while clips decoded.
        if (!playingRef.current) return;
        await invoke("audio_play", {
          from: frameRef.current / fps,
          duration,
        });
      } else {
        await invoke("audio_pause");
        await invoke("seek", { time: frameRef.current / fps });
      }
    } catch (e) {
      console.error(e);
    }
  }, [project, fps, duration, buildAudioClips]);

  const pauseBackend = useCallback(() => {
    if (playingRef.current) {
      setPlaying(false);
      invoke("set_playing", { playing: false }).catch(console.error);
    }
    invoke("audio_pause").catch(() => {});
    // Cancel any in-flight render so scrubbing is instant.
    renderingRef.current = false;
    if (pendingRenderRef.current !== null) {
      window.clearTimeout(pendingRenderRef.current);
      pendingRenderRef.current = null;
    }
  }, []);

  const seekToFrame = useCallback((frame: number) => {
    const clamped = Math.max(0, Math.min(durationFrames, Math.round(frame)));
    pauseBackend();
    if (frameRef.current === clamped) return;
    setCurrentFrame(clamped);
    invoke("seek", { time: clamped / fps }).catch(console.error);
    invoke("audio_seek", { time: clamped / fps }).catch(() => {});
  }, [durationFrames, fps, pauseBackend]);

  // ── Timeline markers ──────────────────────────────────────────────────────
  const replaceMarkers = useCallback((next: Marker[]) => {
    setProject(p => (p ? { ...p, markers: next } : p));
  }, []);

  const addMarker = useCallback(async () => {
    if (activeCompIdRef.current) {
      flashStatus("Markers belong to the main timeline");
      return;
    }
    const time = Math.min(duration, Math.max(0, frameRef.current / fps));
    try {
      const next = await invoke<Marker[]>("add_marker", { time, name: null });
      replaceMarkers(next);
      flashStatus(`Marker at ${formatRulerLabel(time)}`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not add marker");
    }
  }, [duration, fps, flashStatus, replaceMarkers]);

  const removeMarker = useCallback(async (markerId: string) => {
    try {
      const next = await invoke<Marker[]>("remove_marker", { markerId });
      replaceMarkers(next);
    } catch (e) {
      console.error(e);
      flashStatus("Could not remove marker");
    }
  }, [flashStatus, replaceMarkers]);

  const renameMarker = useCallback(async (markerId: string, name: string) => {
    try {
      const next = await invoke<Marker[]>("rename_marker", { markerId, name });
      replaceMarkers(next);
    } catch (e) {
      console.error(e);
      flashStatus("Could not rename marker");
    }
  }, [flashStatus, replaceMarkers]);

  const startMarkerRename = useCallback((marker: Marker) => {
    markerEditCancelRef.current = false;
    setEditingMarkerId(marker.id);
    setMarkerNameDraft(marker.name);
  }, []);

  const commitMarkerRename = useCallback(() => {
    const markerId = editingMarkerId;
    const cancelled = markerEditCancelRef.current;
    markerEditCancelRef.current = false;
    setEditingMarkerId(null);
    if (!markerId || cancelled) return;
    void renameMarker(markerId, markerNameDraft);
  }, [editingMarkerId, markerNameDraft, renameMarker]);

  const seekToMarker = useCallback((marker: Marker) => {
    seekToFrame(Math.round(marker.time * fps));
  }, [fps, seekToFrame]);

  const beginMarkerDrag = useCallback((marker: Marker, e: ReactPointerEvent<HTMLElement>) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    const ruler = e.currentTarget.parentElement;
    if (!ruler) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    markerDragRef.current = {
      id: marker.id,
      ruler,
      time: marker.time,
      startX: e.clientX,
    };
  }, []);

  const moveMarkerDrag = useCallback((e: ReactPointerEvent<HTMLElement>) => {
    const drag = markerDragRef.current;
    if (!drag) return;
    // Treat sub-3px jitter as a click so a double-click to rename does not
    // nudge the marker by a pixel.
    if (Math.abs(e.clientX - drag.startX) < 3) return;
    const rect = drag.ruler.getBoundingClientRect();
    const time = Math.min(duration, Math.max(0, pxToTime(e.clientX - rect.left - TRACK_GUTTER_PX)));
    drag.time = time;
    setProject(p => p
      ? { ...p, markers: (p.markers ?? []).map(m => m.id === drag.id ? { ...m, time } : m) }
      : p);
  }, [duration, pxToTime]);

  const endMarkerDrag = useCallback(async (e: ReactPointerEvent<HTMLElement>) => {
    const drag = markerDragRef.current;
    markerDragRef.current = null;
    if (!drag) return;
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    // A near-stationary press is a click: leave the marker where it is and let
    // the click handler seek to it.
    if (Math.abs(e.clientX - drag.startX) < 3) return;
    try {
      const next = await invoke<Marker[]>("move_marker", {
        markerId: drag.id,
        time: drag.time,
      });
      replaceMarkers(next);
    } catch (err) {
      console.error(err);
      flashStatus("Could not move marker");
    }
  }, [flashStatus, replaceMarkers]);

  const stepFrame = useCallback((dir: -1 | 1) => {
    pauseBackend();
    seekToFrame(frameRef.current + dir);
  }, [seekToFrame, pauseBackend]);

  // Jump the playhead to the nearest keyframe of the selected layer.
  const jumpToKeyframe = useCallback((dir: -1 | 1) => {
    if (!selectedLayer) {
      flashStatus("Select a layer first");
      return;
    }
    const times = keyframeTimes(selectedLayer)
      .map(time => selectedLayer.startTime + time)
      .sort((a, b) => a - b);
    const playhead = frameRef.current / fps;
    const target = dir > 0
      ? times.find(time => time > playhead + 1e-4)
      : [...times].reverse().find(time => time < playhead - 1e-4);
    if (target === undefined) {
      flashStatus(dir > 0 ? "No keyframe after the playhead" : "No keyframe before the playhead");
      return;
    }
    seekToFrame(Math.round(target * fps));
  }, [selectedLayer, fps, seekToFrame, flashStatus]);

  // ── Export / render queue ──────────────────────────────────────────────────
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let disposed = false;
    listen<ExportProgress>("export-progress", event => {
      setExportProgress(event.payload);
    })
      .then(fn => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(console.error);
    return () => {
      disposed = true;
      unlisten?.();
    };
  }, []);

  const openExport = useCallback(() => {
    setExportError("");
    setExportFallback("");
    setExportProgress(null);
    setExportOpen(true);
  }, []);

  const chooseExportCodec = useCallback((codec: ExportCodec) => {
    setExportCodec(codec);
    window.localStorage.setItem("openflow.exportCodec", codec);
  }, []);

  const changeExportBitrate = useCallback((value: string) => {
    setExportBitrate(value);
    window.localStorage.setItem("openflow.exportBitrate", value);
  }, []);

  const changeExportScale = useCallback((value: number) => {
    const clamped = Number.isFinite(value)
      ? Math.min(EXPORT_MAX_SCALE, Math.max(EXPORT_MIN_SCALE, value))
      : 1;
    setExportScale(clamped);
    window.localStorage.setItem("openflow.exportScale", String(clamped));
  }, []);

  const chooseExportScale = useCallback((value: number) => {
    const clamped = Math.min(EXPORT_MAX_SCALE, Math.max(EXPORT_MIN_SCALE, value));
    setExportScale(clamped);
    window.localStorage.setItem("openflow.exportScale", String(clamped));
  }, []);

  const chooseExportQuality = useCallback((quality: ExportQuality) => {
    setExportQuality(quality);
    window.localStorage.setItem("openflow.exportQuality", quality);
  }, []);

  const chooseExportAudio = useCallback((enabled: boolean) => {
    setExportAudio(enabled);
    window.localStorage.setItem("openflow.exportAudio", String(enabled));
  }, []);

  const chooseExportFpsCustom = useCallback((value: string) => {
    setExportFpsCustom(value);
    window.localStorage.setItem("openflow.exportFpsCustom", value);
  }, []);

  const toggleExportAudio = useCallback((enabled: boolean) => {
    setExportAudio(enabled);
    window.localStorage.setItem("openflow.exportAudio", String(enabled));
  }, []);

  const chooseExportFps = useCallback((choice: ExportFpsChoice) => {
    setExportFps(choice);
    window.localStorage.setItem("openflow.exportFps", choice);
  }, []);

  const changeExportFpsCustom = useCallback((value: string) => {
    setExportFpsCustom(value);
    window.localStorage.setItem("openflow.exportFpsCustom", value);
  }, []);

  // Audio-only exports are WAV files, so retarget a previously chosen `.mp4`
  // path instead of writing a RIFF file under a video extension.
  const toggleExportAudioOnly = useCallback((enabled: boolean) => {
    setExportAudioOnly(enabled);
    setExportPath(prev => (prev.trim() ? replaceExtension(prev, enabled ? "wav" : "mp4") : prev));
  }, []);

  const changeWavRate = useCallback((rate: number) => {
    setExportWavRate(rate);
    window.localStorage.setItem("openflow.exportWavRate", String(rate));
  }, []);

  const changeWavBits = useCallback((bits: 16 | 24) => {
    setExportWavBits(bits);
    window.localStorage.setItem("openflow.exportWavBits", String(bits));
  }, []);

  const clearRange = useCallback(() => {
    setRangeStart(null);
    setRangeEnd(null);
  }, []);

  // Restore defaults and drop the persisted keys so a reset is not undone by
  // the next session.
  const resetExportSettings = useCallback(() => {
    setExportScale(1);
    setExportQuality("balanced");
    setExportAudio(true);
    setExportAudioOnly(false);
    setExportFps("project");
    setExportFpsCustom("");
    setExportCodec("h264");
    setExportBitrate("");
    clearRange();
    window.localStorage.removeItem("openflow.exportScale");
    window.localStorage.removeItem("openflow.exportQuality");
    window.localStorage.removeItem("openflow.exportAudio");
    window.localStorage.removeItem("openflow.exportFps");
    window.localStorage.removeItem("openflow.exportFpsCustom");
    window.localStorage.removeItem("openflow.exportCodec");
    window.localStorage.removeItem("openflow.exportBitrate");
  }, [clearRange]);

  // Escape closes the export modal. The capture-phase listener runs before the
  // editor's global shortcuts so Escape does not also clear the layer selection,
  // and it stays inert while an export is running.
  useEffect(() => {
    if (!exportOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== "Escape" || exportRunning) return;
      e.preventDefault();
      e.stopPropagation();
      setExportOpen(false);
    };
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, [exportOpen, exportRunning]);

  const pickExportPath = useCallback(async () => {
    if (!project) return;
    const extension = exportAudioOnly ? "wav" : "mp4";
    try {
      const chosen = await invoke<string | null>("choose_export_path", {
        kind: extension,
        defaultName: `${project.name || "openflow"}-export.${extension}`,
      });
      if (chosen) {
        setExportPath(chosen);
        setExportError("");
      }
    } catch (e) {
      setExportError(String(e));
    }
  }, [project, exportAudioOnly]);

  const startExport = useCallback(async () => {
    if (!project || exportRunning) return;
    if (!exportPath.trim()) {
      setExportError("Choose an output file first.");
      return;
    }

    const quality = EXPORT_QUALITY[exportQuality];
    // "Export this pre-comp" uses the open composition's size/duration/fps;
    // the backend renders and mixes that comp instead of the main timeline.
    const targetPrecomp = exportPrecomp ? activePrecomp : null;
    const comp = targetPrecomp
      ? {
          width: targetPrecomp.width,
          height: targetPrecomp.height,
          duration: targetPrecomp.duration,
          fps: project.composition.fps,
        }
      : project.composition;
    const compDuration = Math.max(0, comp.duration);
    // Resolve the session range against the composition. An empty or inverted
    // range means "full composition", matching the backend normalization.
    const requestedStart = rangeStart ?? 0;
    const requestedEnd = rangeEnd ?? compDuration;
    const rangeValid = requestedEnd > requestedStart;
    const exportStart = rangeValid ? Math.max(0, requestedStart) : 0;
    const exportEnd = rangeValid ? Math.min(compDuration, requestedEnd) : compDuration;
    const exportFpsValue = resolveExportFps(exportFps, exportFpsCustom, comp.fps);
    const width = Math.round(comp.width * exportScale);
    const height = Math.round(comp.height * exportScale);
    const frames = Math.max(
      1,
      Math.round((exportEnd - exportStart) * exportFpsValue)
    );
    const parsedBitrate = Number(exportBitrate);
    const bitrateMbps =
      exportBitrate.trim() !== "" && Number.isFinite(parsedBitrate)
        ? parsedBitrate
        : undefined;

    pauseBackend();
    setExportError("");
    setExportFallback("");
    setExportRunning(true);
    setExportProgress({
      frame: 0,
      total: frames,
      phase: exportAudioOnly ? "audio" : "rendering",
      width,
      height,
      output: exportPath,
    });

    try {
      const result = await invoke<ExportResult>("export_video", {
        path: exportPath,
        scale: exportScale,
        crf: quality.crf,
        preset: quality.preset,
        includeAudio: exportAudio,
        codec: exportCodec,
        bitrateMbps,
        rangeStart: rangeValid ? exportStart : undefined,
        rangeEnd: rangeValid ? exportEnd : undefined,
        fpsOverride: exportFps === "project" ? undefined : exportFpsValue,
        audioOnly: exportAudioOnly,
        compId: targetPrecomp ? targetPrecomp.id : undefined,
        audioRate: exportAudioOnly ? exportWavRate : undefined,
        audioBits: exportAudioOnly ? exportWavBits : undefined,
      });
      const output = result.output;
      const fallback = result.fallback ?? "";
      setExportFallback(fallback);
      setExportJobs(jobs => [
        {
          id: ++exportJobIdRef.current,
          path: output,
          width,
          height,
          frames,
          codec: result.codec,
          status: "done" as ExportJob["status"],
        },
        ...jobs,
      ].slice(0, 8));
      flashStatus(fallback || `Exported ${output.split(/[\\/]/).pop()} (${result.codec})`);
    } catch (e) {
      const message = String(e);
      const cancelled = message.toLowerCase().includes("cancel");
      setExportJobs(jobs => [
        {
          id: ++exportJobIdRef.current,
          path: exportPath,
          width,
          height,
          frames,
          status: (cancelled ? "cancelled" : "failed") as ExportJob["status"],
        },
        ...jobs,
      ].slice(0, 8));
      if (cancelled) {
        flashStatus("Export cancelled");
      } else {
        setExportError(message);
        flashStatus("Export failed");
      }
    } finally {
      setExportRunning(false);
    }
  }, [project, activeCompId, activePrecomp, exportPrecomp, exportRunning, exportPath, exportQuality, exportScale, exportAudio, exportAudioOnly, exportWavRate, exportWavBits, exportFps, exportFpsCustom, exportCodec, exportBitrate, rangeStart, rangeEnd, flashStatus, pauseBackend]);

  const cancelExport = useCallback(() => {
    invoke("cancel_export").catch(console.error);
    flashStatus("Stopping export…");
  }, [flashStatus]);

  const exportCurrentFrame = useCallback(async () => {
    if (!project) return;
    try {
      const chosen = await invoke<string | null>("choose_export_path", {
        kind: "png",
        defaultName: `${project.name || "openflow"}-frame-${currentFrame}.png`,
      });
      if (!chosen) return;
      const output = await invoke<string>("export_frame", {
        path: chosen,
        timeSeconds: currentFrame / fps,
        compId: activeCompId ?? undefined,
      });
      flashStatus(`Frame saved to ${output.split(/[\\/]/).pop()}`);
    } catch (e) {
      setExportError(String(e));
      flashStatus("Frame export failed");
    }
  }, [project, currentFrame, fps, activeCompId, flashStatus]);

  // Loop window in frames. The In/Out points are timeline times; either can be
  // missing, in which case the composition edge stands in.
  const loopStartFrame = Math.min(
    Math.max(0, Math.round((rangeStart ?? 0) * fps)),
    Math.max(0, durationFrames - 1),
  );
  const loopEndFrame = Math.min(
    Math.max(1, durationFrames),
    Math.max(loopStartFrame + 1, Math.round((rangeEnd ?? duration) * fps)),
  );
  const loopActive = loopEnabled && loopEndFrame > loopStartFrame;
  const loopRangeRef = useRef({ active: false, start: 0, end: 0 });
  loopRangeRef.current = { active: loopActive, start: loopStartFrame, end: loopEndFrame };

  // Playback clock — back-pressured: only advances when compositor is idle.
  useEffect(() => {
    if (!playing) return;
    let raf = 0;
    let last = performance.now();
    let acc = 0;
    const tick = (now: number) => {
      const dt = (now - last) / 1000;
      last = now;
      acc += dt * fps;
      // Only advance the playhead when the compositor isn't busy. This
      // prevents building up dozens of stale render requests when video
      // decode makes each frame take 50–200 ms.
      if (acc >= 1 && !renderingRef.current) {
        const advance = Math.floor(acc);
        acc -= advance;
        const current = frameRef.current;
        let next = current + advance;
        const loop = loopRangeRef.current;
        if (loop.active && next >= loop.end) {
          // Wrap inside the In/Out window and pull the audio mixer back with
          // the picture so a loop does not drift out of sync.
          const span = Math.max(1, loop.end - loop.start);
          next = loop.start + ((next - loop.end) % span);
          invoke("audio_seek", { time: next / fps }).catch(() => {});
          invoke("seek", { time: next / fps }).catch(() => {});
        }
        if (next >= durationFrames) next %= durationFrames;
        frameRef.current = next;
        setCurrentFrame(next);
      }
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(raf);
  }, [playing, fps, durationFrames]);

  // Drift correction — the audio mixer runs on the output device clock, which
  // is the real time source. The RAF clock above stays smooth, but if decode
  // makes it fall behind, snap the playhead back to the mixer's position.
  useEffect(() => {
    if (!playing) return;
    // The mixer starts after its clips finish decoding, so its position can
    // sit still for a while. Anchor to the first reading and only correct once
    // the clock has actually moved; that way a slow decode or a machine with
    // no output device cannot drag the playhead back to zero.
    let baseline: number | null = null;
    const correct = async () => {
      try {
        const position = await invoke<number>("audio_position");
        if (!playingRef.current) return;
        if (baseline === null) {
          baseline = position;
          return;
        }
        // A large backward jump is a loop or a scrub, not drift.
        if (position < baseline - 0.5) {
          baseline = position;
          return;
        }
        if (position - baseline < 0.2) return;
        const target =
          ((position * fps) % durationFrames + durationFrames) % durationFrames;
        const current = frameRef.current;
        let diff = Math.abs(target - current);
        diff = Math.min(diff, durationFrames - diff);
        if (diff > fps * 0.15) {
          setCurrentFrame(Math.round(target) % durationFrames);
        }
      } catch {
        /* no audio position available; the wall clock is all we have */
      }
    };
    const timer = window.setInterval(() => { void correct(); }, 500);
    return () => window.clearInterval(timer);
  }, [playing, fps, durationFrames]);

  // Output level meters. Poll the mixer's block peak while playing and let the
  // bars fall between samples, so they read as a VU rather than flickering.
  useEffect(() => {
    if (!playing) {
      setAudioLevel([0, 0]);
      return;
    }
    let cancelled = false;
    const timer = window.setInterval(() => {
      invoke<[number, number]>("audio_levels")
        .then(([left, right]) => {
          if (cancelled) return;
          setAudioLevel(prev => [
            Math.max(left, prev[0] * 0.7),
            Math.max(right, prev[1] * 0.7),
          ]);
        })
        .catch(() => {});
    }, 60);
    return () => {
      cancelled = true;
      window.clearInterval(timer);
    };
  }, [playing]);

  // Space toggles playback, arrows step frames, Ctrl+Z/Y history, Ctrl+S/O files
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (isTypingTarget(e.target)) return;
      // Editor shortcuts stay out of the way while a modal or menu is open.
      if (showProjectSettings || showNewProjectModal || exportOpen || showAppSettings || fileMenuOpen) return;
      const mod = e.ctrlKey || e.metaKey;
      if (mod && e.key.toLowerCase() === "z") {
        e.preventDefault();
        void applyHistory(e.shiftKey ? "redo" : "undo");
        return;
      }
      if (mod && e.key.toLowerCase() === "y") {
        e.preventDefault();
        void applyHistory("redo");
        return;
      }
      // Z-order: Ctrl+] forward, Ctrl+[ backward.
      if (mod && (e.key === "]" || e.key === "[")) {
        e.preventDefault();
        void moveLayerOrder(e.key === "]" ? 1 : -1);
        return;
      }
      if (mod && e.key.toLowerCase() === "s") {
        e.preventDefault();
        if (e.shiftKey) void saveProjectAs();
        else void saveProject();
        return;
      }
      if (mod && e.key.toLowerCase() === "o") {
        e.preventDefault();
        void openProject();
        return;
      }
      if (e.code === "Space") { e.preventDefault(); void togglePlay(); }
      if (e.code === "ArrowRight") { e.preventDefault(); stepFrame(1); }
      if (e.code === "ArrowLeft") { e.preventDefault(); stepFrame(-1); }
      // Previous/next keyframe of the selected layer.
      if (!mod && !e.altKey && (e.key === "," || e.key === ".")) {
        e.preventDefault();
        jumpToKeyframe(e.key === "." ? 1 : -1);
        return;
      }
      if (!mod && !e.altKey && !e.shiftKey && e.key.toLowerCase() === "l") {
        e.preventDefault();
        setLoopEnabled(!loopEnabled);
        flashStatus(loopEnabled ? "Loop off" : "Looping In/Out");
        return;
      }
      // Mark an export in/out point at the playhead. Pre-comp editing has its
      // own local time base, so the range only applies to the main timeline.
      if (!mod && !e.altKey && !e.shiftKey && !activePrecomp) {
        const key = e.key.toLowerCase();
        if (key === "m") {
          e.preventDefault();
          void addMarker();
          return;
        }
        if (key === "i" || key === "o") {
          e.preventDefault();
          const time = Math.min(duration, Math.max(0, frameRef.current / fps));
          const rounded = Math.round(time * 1000) / 1000;
          if (key === "i") {
            setRangeStart(rounded);
            setRangeEnd(prev => (prev !== null && prev <= rounded ? null : prev));
            flashStatus(`In point set to ${rounded.toFixed(2)}s`);
          } else {
            setRangeEnd(rounded);
            setRangeStart(prev => (prev !== null && prev >= rounded ? null : prev));
            flashStatus(`Out point set to ${rounded.toFixed(2)}s`);
          }
          return;
        }
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [togglePlay, stepFrame, jumpToKeyframe, loopEnabled, moveLayerOrder, applyHistory, saveProject, saveProjectAs, openProject, showProjectSettings, showNewProjectModal, exportOpen, fileMenuOpen, activePrecomp, duration, fps, flashStatus, addMarker]);

  // Evaluate the primary selected layer from the Rust animation engine
  useEffect(() => {
    if (!primaryLayerId || playing) return;
    let cancelled = false;
    invoke<EvaluatedTransform>("evaluate_layer", {
      layerId: primaryLayerId,
      time: currentFrame / fps,
    })
      .then(t => { if (!cancelled) setTransform(t); })
      .catch(console.error);
    return () => { cancelled = true; };
  }, [primaryLayerId, currentFrame, fps, layers, playing]);

  // Evaluated generic params (volume, effect params) for the selected layer at
  // the playhead, so the inspector shows what the renderer actually samples
  // instead of the static fallback a keyframed parameter ignores.
  const [paramValues, setParamValues] = useState<Record<string, number>>({});
  useEffect(() => {
    if (!primaryLayerId || playing || !selectedLayer) {
      return;
    }
    const animated = Object.keys(selectedLayer.animation?.params ?? {});
    if (animated.length === 0) {
      setParamValues({});
      return;
    }
    let cancelled = false;
    invoke<Record<string, number>>("evaluate_layer_params", {
      layerId: primaryLayerId,
      time: currentFrame / fps,
    })
      .then(values => { if (!cancelled) setParamValues(values); })
      .catch(console.error);
    return () => { cancelled = true; };
  }, [primaryLayerId, selectedLayer, currentFrame, fps, layers, playing]);

  // Rendered frame data URL from Rust compositor
  const [imageSrc, setImageSrc] = useState<string | null>(null);

  // Request rendered frames from the Rust backend whenever the current frame
  // changes. Requests are throttled to a stable trailing render and stale
  // responses are dropped so scrubbing/playback never shows out-of-order frames.
  useEffect(() => {
    if (!project || currentFrame === lastFrameRef.current) return;
    lastFrameRef.current = currentFrame;
    const key = `${draftPreview ? "d" : "f"}${currentFrame}`;
    const cached = frameCacheRef.current.get(key);
    if (cached) {
      // Showing a cached frame must also invalidate any render already in
      // flight, otherwise a late response could overwrite this frame.
      previewSeqRef.current += 1;
      if (pendingRenderRef.current !== null) {
        window.clearTimeout(pendingRenderRef.current);
        pendingRenderRef.current = null;
      }
      setImageSrc(cached);
      return;
    }

    if (pendingRenderRef.current !== null) {
      window.clearTimeout(pendingRenderRef.current);
    }
    const seq = ++previewSeqRef.current;
    const delay = Math.max(0, 40 - (performance.now() - lastRequestMsRef.current));
    // Mark that a render is now in flight so the RAF loop back-pressure stops
    // advancing the playhead until this one lands.
    renderingRef.current = true;
    pendingRenderRef.current = window.setTimeout(() => {
      lastRequestMsRef.current = performance.now();
      invoke<string>("render_frame_command", {
        timeSeconds: currentFrame / fps,
        // Playback runs at the decoder's native preview width (640 px), which
        // avoids compositing and PNG-encoding pixels that were never decoded.
        // A paused frame gets the sharper 960 px preview. Draft mode halves
        // both so playback stays smooth on heavy compositions.
        maxWidth: draftPreview
          ? (playingRef.current ? 320 : 480)
          : (playingRef.current ? 640 : 960),
        compId: activeCompId ?? undefined,
      })
        .then(dataUrl => {
          frameCacheRef.current.set(key, dataUrl as string);
          if (seq === previewSeqRef.current) {
            setImageSrc(dataUrl as string);
          }
          // Free the slot so the RAF can advance again. The back-pressured
          // RAF will likely fire on its next tick (~16 ms) with accumulated
          // time and jump forward several frames if needed.
          renderingRef.current = false;
          pendingRenderRef.current = null;
          // Keep the decode-ahead window warm while playing. Re-anchoring
          // every ~200 ms cancels a stale pass and follows the playhead.
          if (playingRef.current && !activeCompId) {
            const nowMs = performance.now();
            if (nowMs - lastPrefetchMsRef.current > 200) {
              lastPrefetchMsRef.current = nowMs;
              void invoke("prefetch_preview", {
                timeSeconds: currentFrame / fps,
                fps,
                frames: 30,
                maxWidth: draftPreview ? 320 : 640,
              }).catch(() => {});
            }
          }
          // Bound the frontend frame cache. Entries are removed by distance
          // from the playhead so looping does not leave old frames pinned.
          if (frameCacheRef.current.size > 240) {
            const distance = (k: string) => {
              const raw = Math.abs(Number(k.slice(1)) - currentFrame);
              return Math.min(raw, Math.max(0, durationFrames - raw));
            };
            const ordered = [...frameCacheRef.current.keys()]
              .sort((a, b) => distance(b) - distance(a));
            for (const stale of ordered.slice(0, ordered.length - 200)) {
              frameCacheRef.current.delete(stale);
            }
          }
        })
        .catch(e => {
          renderingRef.current = false;
          pendingRenderRef.current = null;
          console.error("preview render failed", e);
        });
    }, delay);

    return () => {
      if (pendingRenderRef.current !== null) {
        window.clearTimeout(pendingRenderRef.current);
      }
    };
  }, [currentFrame, project, fps, activeCompId, draftPreview]);

  // Decode-ahead: start warming frames as soon as playback begins and cancel
  // the pass when it stops, so a paused editor does not keep decoding.
  useEffect(() => {
    // Prefetch is defined for the main composition only; a pre-comp preview
    // decodes through the normal on-demand path.
    if (activeCompId) return;
    if (!playing) {
      void invoke("prefetch_preview", {
        timeSeconds: 0,
        fps,
        frames: 0,
        maxWidth: 640,
      }).catch(() => {});
      return;
    }
    lastPrefetchMsRef.current = 0;
    void invoke("prefetch_preview", {
      timeSeconds: frameRef.current / fps,
      fps,
      frames: 30,
      maxWidth: draftPreview ? 320 : 640,
    }).catch(() => {});
    return () => {
      void invoke("prefetch_preview", {
        timeSeconds: 0,
        fps,
        frames: 0,
        maxWidth: 640,
      }).catch(() => {});
    };
  }, [playing, fps, draftPreview]);

  // ── Layer operations ───────────────────────────────────────────────────────
  const addLayer = useCallback(async (layerType: string) => {
    if (!project) return;
    setAddMenuOpen(false);
    try {
      const layer = await invoke<Layer>("add_layer", {
        spec: {
          layerType,
          name: `${layerType.charAt(0).toUpperCase()}${layerType.slice(1)} ${layers.length + 1}`,
          startTime: currentFrame / fps,
          shapeType: layerType === "shape" ? "rectangle" : undefined,
        },
        compId: activeCompId ?? undefined,
      });
      await refresh();
      applyLayerSelection([layer.id], layer.id);
      flashStatus(`Added ${layer.name}`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not add layer");
    }
  }, [project, layers.length, currentFrame, fps, activeCompId, refresh, applyLayerSelection, flashStatus]);

  const createPrecompLayer = useCallback(async () => {
    if (!project) return;
    setAddMenuOpen(false);
    try {
      const precomp = await invoke<Precomp>("create_precomp", {
        name: `Pre-comp ${(project.precomps?.length ?? 0) + 1}`,
        compId: activeCompId ?? undefined,
      });
      const layer = await invoke<Layer>("add_layer", {
        spec: {
          layerType: "precomp",
          name: precomp.name,
          startTime: currentFrame / fps,
          precompId: precomp.id,
        },
        compId: activeCompId ?? undefined,
      });
      await refresh();
      applyLayerSelection([layer.id], layer.id);
      flashStatus(`Created ${precomp.name}`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not create pre-comp");
    }
  }, [project, activeCompId, currentFrame, fps, refresh, applyLayerSelection, flashStatus]);

  const enterPrecomp = useCallback((precompId: string) => {
    const precomp = project?.precomps?.find(candidate => candidate.id === precompId);
    if (!precomp) {
      flashStatus("Pre-comp not found");
      return;
    }
    if (activeCompId) setPrecompStack(prev => [...prev, activeCompId]);
    activeCompIdRef.current = precomp.id;
    setActiveCompId(precomp.id);
    setLayers(precomp.layers);
    applyLayerSelection([], null);
    setCurrentFrame(0);
    invalidatePreview();
    flashStatus(`Editing ${precomp.name}`);
  }, [project, activeCompId, applyLayerSelection, invalidatePreview, flashStatus]);

  const exitPrecomp = useCallback(() => {
    const parent = precompStack.length > 0
      ? precompStack[precompStack.length - 1]
      : null;
    setPrecompStack(prev => prev.slice(0, -1));
    activeCompIdRef.current = parent;
    setActiveCompId(parent);
    setLayers(project ? layersForComp(project, parent) : []);
    applyLayerSelection([], null);
    setCurrentFrame(0);
    invalidatePreview();
    flashStatus(parent ? "Back to parent pre-comp" : "Main composition");
  }, [precompStack, project, applyLayerSelection, invalidatePreview, flashStatus]);

  const explodeSelectedPrecomp = useCallback(async () => {
    const layer = layers.find(candidate => candidate.id === primaryLayerId);
    if (!layer || layer.layerType !== "Precomp") return;
    try {
      const p = await invoke<Project>("explode_precomp", { layerId: layer.id });
      applyProject(p);
      applyLayerSelection([], null);
      flashStatus("Pre-comp merged into composition");
    } catch (e) {
      console.error(e);
      flashStatus("Could not explode pre-comp");
    }
  }, [layers, primaryLayerId, applyProject, applyLayerSelection, flashStatus]);

  const enterSelectedPrecomp = useCallback(() => {
    const layer = layers.find(candidate => candidate.id === primaryLayerId);
    if (layer?.precompId) enterPrecomp(layer.precompId);
  }, [layers, primaryLayerId, enterPrecomp]);

  const importMedia = useCallback(async () => {
    setAddMenuOpen(false);
    try {
      const layer = await invoke<Layer | null>("import_media", {
        compId: activeCompId ?? undefined,
      });
      if (!layer) return;
      await refresh();
      applyLayerSelection([layer.id], layer.id);
      flashStatus(`Imported ${layer.name}`);
    } catch (e) {
      console.error(e);
      flashStatus("Import failed");
    }
  }, [activeCompId, refresh, applyLayerSelection, flashStatus]);

  // Import an .srt as one text layer per cue. Subtitles always land on the main
  // timeline; pre-comp captions would need their own timebase.
  const importSubtitles = useCallback(async () => {
    setAddMenuOpen(false);
    if (activeCompIdRef.current) {
      flashStatus("Return to the main timeline to import subtitles");
      return;
    }
    try {
      const created = await invoke<Layer[]>("import_subtitles");
      if (created.length === 0) return;
      await refresh();
      applyLayerSelection(created.map(layer => layer.id), created[created.length - 1].id);
      flashStatus(`Imported ${created.length} subtitle${created.length === 1 ? "" : "s"}`);
    } catch (e) {
      console.error(e);
      flashStatus("Subtitle import failed");
    }
  }, [refresh, applyLayerSelection, flashStatus]);

  // Drag-and-drop import. Tauri intercepts OS file drops, so the HTML5 drop
  // events never fire; enter/over only toggle the drop hint.
  useEffect(() => {
    let unlisten: (() => void) | undefined;
    let cancelled = false;
    getCurrentWebview()
      .onDragDropEvent(event => {
        if (event.payload.type === "drop") {
          setDragActive(false);
          const paths = event.payload.paths;
          if (!paths.length) return;
          const projectPaths = paths.filter(path => path.toLowerCase().endsWith(".ofproj"));
          const mediaPaths = paths.filter(path => !path.toLowerCase().endsWith(".ofproj"));
          void (async () => {
            let projectReady = project !== null;
            if (projectPaths.length > 0) {
              if (project) {
                // Never replace an open project from a drop; the user must
                // close it first so unsaved work cannot be lost silently.
                flashStatus("Save and close the current project before opening another");
              } else if (await openProjectPath(projectPaths[0])) {
                projectReady = true;
              }
            }
            if (!mediaPaths.length) return;
            if (!projectReady) {
              flashStatus("Open a project before importing media");
              return;
            }
            try {
              const added = await invoke<Layer[]>("import_media_path", {
                paths: mediaPaths,
                compId: activeCompId ?? undefined,
              });
              if (!added.length) {
                flashStatus("No supported media in that drop");
                return;
              }
              await refresh();
              applyLayerSelection([added[added.length - 1].id], added[added.length - 1].id);
              flashStatus(
                added.length === 1
                  ? `Imported ${added[0].name}`
                  : `Imported ${added.length} files`
              );
            } catch (e) {
              console.error(e);
              flashStatus("Import failed");
            }
          })();
        } else {
          setDragActive(event.payload.type === "enter" || event.payload.type === "over");
        }
      })
      .then(fn => {
        if (cancelled) fn();
        else unlisten = fn;
      })
      .catch(console.error);
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [activeCompId, project, openProjectPath, refresh, applyLayerSelection, flashStatus]);

  // ── Clipboard / batch operations ──────────────────────────────────────────
  const cloneSelectedLayers = useCallback((): Layer[] => {
    const selected = new Set(selectedLayerIds);
    return layers
      .filter(layer => selected.has(layer.id))
      .map(layer => JSON.parse(JSON.stringify(layer)) as Layer);
  }, [layers, selectedLayerIds]);

  const deleteSelectedLayers = useCallback(async () => {
    if (selectedLayerIds.length === 0) return;
    const selected = layers.filter(layer => selectedLayerIds.includes(layer.id));
    const removable = selected.filter(layer => !layer.locked);
    if (removable.length === 0) {
      flashStatus("Layer is locked");
      return;
    }
    const skipped = selected.length - removable.length;
    try {
      const p = await invoke<Project>("delete_layers", {
        ids: removable.map(layer => layer.id),
      });
      applyProject(p);
      const remaining = selected.filter(layer => layer.locked).map(layer => layer.id);
      applyLayerSelection(remaining, remaining[0] ?? null);
      const summary = removable.length > 1
        ? `Deleted ${removable.length} layers`
        : "Layer deleted";
      flashStatus(skipped > 0 ? `${summary} · ${skipped} locked skipped` : summary);
    } catch (e) {
      console.error(e);
      flashStatus("Could not delete layers");
    }
  }, [selectedLayerIds, layers, applyProject, applyLayerSelection, flashStatus]);

  const rippleDeleteSelectedLayers = useCallback(async () => {
    if (selectedLayerIds.length === 0) return;
    const selected = layers.filter(layer => selectedLayerIds.includes(layer.id));
    const removable = selected.filter(layer => !layer.locked);
    if (removable.length === 0) {
      flashStatus("Layer is locked");
      return;
    }
    const skipped = selected.length - removable.length;
    try {
      const p = await invoke<Project>("ripple_delete_layers", {
        ids: removable.map(layer => layer.id),
      });
      applyProject(p);
      // Locked selected layers survive the ripple; keep them selected.
      const remaining = selected.filter(layer => layer.locked).map(layer => layer.id);
      applyLayerSelection(remaining, remaining[0] ?? null);
      const summary = removable.length > 1
        ? `Ripple deleted ${removable.length} layers`
        : "Layer ripple deleted";
      flashStatus(skipped > 0 ? `${summary} · ${skipped} locked skipped` : summary);
    } catch (e) {
      console.error(e);
      flashStatus("Could not ripple delete layers");
    }
  }, [selectedLayerIds, layers, applyProject, applyLayerSelection, flashStatus]);

  const groupSelectedLayers = useCallback(async () => {
    if (selectedLayerIds.length < 2) {
      flashStatus("Select at least two layers to group");
      return;
    }
    try {
      const p = await invoke<Project>("group_layers", { ids: selectedLayerIds });
      applyProject(p);
      flashStatus(`Grouped ${selectedLayerIds.length} layers`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not group layers");
    }
  }, [selectedLayerIds, applyProject, flashStatus]);

  const ungroupSelectedLayers = useCallback(async () => {
    if (selectedLayerIds.length === 0) return;
    try {
      const p = await invoke<Project>("ungroup_layers", { ids: selectedLayerIds });
      applyProject(p);
      flashStatus("Ungrouped layers");
    } catch (e) {
      console.error(e);
      flashStatus("Could not ungroup layers");
    }
  }, [selectedLayerIds, applyProject, flashStatus]);

  // Split at the playhead. With no selection the topmost layer under the
  // playhead is split instead, matching the "razor" tool. Linked A/V partners
  // are split by the backend, so one call per selected id is enough; asking
  // again for a partner that already moved past the cut is a no-op.
  const splitSelectedLayers = useCallback(async () => {
    const time = currentFrame / fps;
    let targets = selectedLayerIds;
    if (targets.length === 0) {
      const under = layers
        .slice()
        .reverse()
        .find(layer =>
          !layer.locked &&
          layer.startTime < time &&
          time < layer.startTime + layer.duration
        );
      if (!under) {
        flashStatus("Playhead is not over a layer");
        return;
      }
      targets = [under.id];
    }
    const beforeIds = new Set(layers.map(layer => layer.id));
    let latest: Project | null = null;
    let failed = 0;
    for (const id of targets) {
      try {
        latest = await invoke<Project>("split_layer", { layerId: id, time });
      } catch (e) {
        console.error(e);
        failed += 1;
      }
    }
    if (!latest) {
      flashStatus("Could not split layer");
      return;
    }
    applyProject(latest);
    // The new ids are exactly the right halves. Keep them selected so a
    // second press of S splits the right half again rather than a stale clip.
    const rights = layersForComp(latest, activeCompId)
      .filter(layer => !beforeIds.has(layer.id))
      .map(layer => layer.id);
    if (rights.length > 0) {
      applyLayerSelection(rights, rights[rights.length - 1]);
      const summary = `Split ${rights.length} clip${rights.length === 1 ? "" : "s"} at ${frameToTimecode(currentFrame, fps)}`;
      flashStatus(failed > 0 ? `${summary} · ${failed} failed` : summary);
    } else {
      flashStatus("Playhead is outside the selected clips");
    }
  }, [currentFrame, fps, selectedLayerIds, layers, activeCompId, applyProject, applyLayerSelection, flashStatus]);

  const linkSelectedLayers = useCallback(async () => {
    if (selectedLayerIds.length < 2) {
      flashStatus("Select at least two layers to link");
      return;
    }
    try {
      const p = await invoke<Project>("link_layers", { ids: selectedLayerIds });
      applyProject(p);
      flashStatus(`Linked ${selectedLayerIds.length} layers`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not link layers");
    }
  }, [selectedLayerIds, applyProject, flashStatus]);

  const unlinkSelectedLayers = useCallback(async () => {
    if (selectedLayerIds.length === 0) return;
    try {
      const p = await invoke<Project>("unlink_layers", { ids: selectedLayerIds });
      applyProject(p);
      flashStatus("Unlinked layers");
    } catch (e) {
      console.error(e);
      flashStatus("Could not unlink layers");
    }
  }, [selectedLayerIds, applyProject, flashStatus]);

  // One toolbar/menu action: unlink when anything in the selection is linked,
  // otherwise link the selection into a fresh group.
  const toggleSelectedLink = useCallback(() => {
    if (selectionHasLink) void unlinkSelectedLayers();
    else void linkSelectedLayers();
  }, [selectionHasLink, linkSelectedLayers, unlinkSelectedLayers]);

  const copySelectedLayers = useCallback(() => {
    const snapshot = cloneSelectedLayers();
    if (snapshot.length === 0) return;
    clipboardRef.current = snapshot;
    flashStatus(
      snapshot.length > 1
        ? `Copied ${snapshot.length} layers`
        : `Copied ${snapshot[0].name}`
    );
  }, [cloneSelectedLayers, flashStatus]);

  // Paste and duplicate share the backend path: fresh ids, +0.5 s offset and
  // one history step. The returned project tells us which layers are new.
  const insertLayerCopies = useCallback(async (source: Layer[], action: "Paste" | "Duplicate") => {
    if (source.length === 0) return;
    const previousIds = new Set(layers.map(layer => layer.id));
    try {
      const p = await invoke<Project>("insert_layers", {
        layers: source,
        compId: activeCompId ?? undefined,
      });
      const added = layersForComp(p, activeCompId)
        .filter(layer => !previousIds.has(layer.id))
        .map(layer => layer.id);
      applyProject(p);
      if (added.length > 0) {
        applyLayerSelection(added, added[added.length - 1]);
      }
      flashStatus(
        added.length > 1
          ? `${action}d ${added.length} layers`
          : `${action}d layer`
      );
    } catch (e) {
      console.error(e);
      flashStatus(`Could not ${action.toLowerCase()} layers`);
    }
  }, [layers, activeCompId, applyProject, applyLayerSelection, flashStatus]);

  const pasteLayers = useCallback(() => {
    return insertLayerCopies(clipboardRef.current, "Paste");
  }, [insertLayerCopies]);

  const duplicateSelectedLayers = useCallback(() => {
    return insertLayerCopies(cloneSelectedLayers(), "Duplicate");
  }, [cloneSelectedLayers, insertLayerCopies]);

  // ── Snapping ──────────────────────────────────────────────────────────────
  // Candidate times an edge can lock onto. Clip edges, the playhead and the
  // composition bounds outrank whole-second ruler marks when distances tie.
  const collectSnapTargets = useCallback((excludeIds: Set<string>) => {
    const targets: { time: number; priority: number }[] = [
      { time: 0, priority: 0 },
      { time: duration, priority: 0 },
      { time: currentFrame / fps, priority: 0 },
    ];
    for (const candidate of layers) {
      if (excludeIds.has(candidate.id)) continue;
      targets.push({ time: candidate.startTime, priority: 0 });
      targets.push({ time: candidate.startTime + candidate.duration, priority: 0 });
    }
    for (let second = 0; second <= duration; second += 1) {
      targets.push({ time: second, priority: 1 });
    }
    return targets;
  }, [currentFrame, duration, fps, layers]);

  // Return the offset that pulls one of `edges` onto the nearest target. The
  // caller applies the same offset to every moving layer.
  const findSnap = useCallback((
    edges: number[],
    excludeIds: Set<string>,
    pixelsPerSecond: number,
  ): { delta: number; guide: number } | null => {
    if (!snapEnabled || !Number.isFinite(pixelsPerSecond) || pixelsPerSecond <= 0) return null;
    const threshold = SNAP_PX / pixelsPerSecond;
    let best: { distance: number; priority: number; delta: number; guide: number } | null = null;
    for (const target of collectSnapTargets(excludeIds)) {
      for (const edge of edges) {
        const distance = Math.abs(edge - target.time);
        if (distance > threshold) continue;
        if (
          !best ||
          distance < best.distance - 1e-9 ||
          (Math.abs(distance - best.distance) <= 1e-9 && target.priority < best.priority)
        ) {
          best = {
            distance,
            priority: target.priority,
            delta: target.time - edge,
            guide: target.time,
          };
        }
      }
    }
    return best ? { delta: best.delta, guide: best.guide } : null;
  }, [collectSnapTargets, snapEnabled]);

  // ── Timeline drag ─────────────────────────────────────────────────────────
  // Move every selected layer by the same delta. The preview updates locally
  // during the drag; only the final delta goes to the backend, so a drag costs
  // one history step instead of one per pointer move.
  const beginLayerDrag = useCallback((
    layer: Layer,
    e: ReactPointerEvent<HTMLDivElement>,
    order: string[],
  ) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    const additive = e.ctrlKey || e.metaKey;
    const alreadySelected = selectedLayerIds.includes(layer.id);
    let ids: string[];
    let primary: string | null;
    let anchor: string | null;
    let collapseOnClick: string | null = null;
    if (e.shiftKey || additive) {
      const selection = resolveLayerSelection(
        layer.id,
        { ctrlKey: e.ctrlKey, metaKey: e.metaKey, shiftKey: e.shiftKey },
        order,
      );
      ids = selection.ids;
      primary = selection.primary;
      anchor = selection.anchor;
    } else if (alreadySelected) {
      // Keep the multi-selection intact while dragging; a plain click without
      // movement collapses to this layer on pointer up.
      ids = selectedLayerIds;
      primary = layer.id;
      anchor = layer.id;
      collapseOnClick = layer.id;
    } else {
      ids = [layer.id];
      primary = layer.id;
      anchor = layer.id;
    }
    // Dragging a grouped clip drags the whole group; the preview and the
    // committed move must cover the same ids as the backend.
    if (ids.includes(layer.id)) ids = expandGroupedIds(ids);
    applyLayerSelection(ids, primary, anchor);
    if (!ids.includes(layer.id)) return;

    // Locked layers stay selectable but never move. Multi-selection drags
    // silently drop them and report how many were skipped.
    const draggable = ids.filter(id => {
      const candidate = layers.find(item => item.id === id);
      return candidate !== undefined && !candidate.locked;
    });
    const skipped = ids.length - draggable.length;
    if (skipped > 0) {
      flashStatus(
        draggable.length === 0
          ? "Layer is locked"
          : `${skipped} locked layer${skipped === 1 ? "" : "s"} skipped`
      );
    }
    if (draggable.length === 0) return;

    const selected = new Set(draggable);
    const startTimes = new Map<string, number>();
    let minStart = Infinity;
    for (const candidate of layers) {
      if (!selected.has(candidate.id)) continue;
      startTimes.set(candidate.id, candidate.startTime);
      minStart = Math.min(minStart, candidate.startTime);
    }
    const body = e.currentTarget.parentElement;
    if (startTimes.size === 0 || !Number.isFinite(minStart) || !body) return;
    // A locked grabbed layer cannot move, so fall back to another draggable
    // layer for the snap edges; the group still shares one delta.
    const grabbedId = draggable.includes(layer.id) ? layer.id : draggable[0];
    const grabbedLayer = layers.find(candidate => candidate.id === grabbedId);
    if (!grabbedLayer) return;
    setSnapGuide(null);
    layerDragRef.current = {
      startX: e.clientX,
      pixelsPerSecond,
      layerIds: draggable,
      startTimes,
      minStart,
      grabbedId,
      grabbedDuration: grabbedLayer.duration,
      moved: false,
      collapseOnClick,
    };
    e.currentTarget.setPointerCapture(e.pointerId);
    e.preventDefault();
  }, [selectedLayerIds, resolveLayerSelection, expandGroupedIds, applyLayerSelection, layers, pixelsPerSecond, flashStatus]);

  // Shared by pointermove and pointerup so the committed delta matches the
  // last rendered preview, including any snap offset.
  const computeLayerDragDelta = useCallback((
    drag: LayerDragState,
    clientX: number,
  ): { delta: number; guide: number | null } => {
    const rawDelta = (clientX - drag.startX) / drag.pixelsPerSecond;
    const grabbedStart = drag.startTimes.get(drag.grabbedId);
    let delta = Math.max(rawDelta, -drag.minStart);
    let guide: number | null = null;
    if (grabbedStart !== undefined) {
      // Snap using the grabbed clip's edges, then move the whole selection by
      // the same delta so multi-select spacing is preserved.
      const snap = findSnap(
        [grabbedStart + rawDelta, grabbedStart + rawDelta + drag.grabbedDuration],
        new Set(drag.layerIds),
        drag.pixelsPerSecond,
      );
      if (snap) {
        delta = Math.max(rawDelta + snap.delta, -drag.minStart);
        const snappedStart = grabbedStart + delta;
        if (
          Math.abs(snappedStart - snap.guide) < 1e-6 ||
          Math.abs(snappedStart + drag.grabbedDuration - snap.guide) < 1e-6
        ) {
          guide = snap.guide;
        }
      }
    }
    return { delta, guide };
  }, [findSnap]);

  const moveLayerDrag = useCallback((e: ReactPointerEvent<HTMLDivElement>) => {
    const drag = layerDragRef.current;
    if (!drag) return;
    const dx = e.clientX - drag.startX;
    if (!drag.moved && Math.abs(dx) < 3) return;
    drag.moved = true;
    const { delta, guide } = computeLayerDragDelta(drag, e.clientX);
    setSnapGuide(guide);
    setLayers(prev => prev.map(layer => {
      const original = drag.startTimes.get(layer.id);
      if (original === undefined) return layer;
      const startTime = Math.max(0, original + delta);
      return startTime === layer.startTime ? layer : { ...layer, startTime };
    }));
    e.preventDefault();
  }, [computeLayerDragDelta]);

  const endLayerDrag = useCallback(async (e: ReactPointerEvent<HTMLDivElement>) => {
    const drag = layerDragRef.current;
    if (!drag) return;
    layerDragRef.current = null;
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    setSnapGuide(null);
    if (!drag.moved) {
      if (drag.collapseOnClick) {
        // A plain click on a grouped clip collapses to the whole group.
        const collapsed = expandGroupedIds([drag.collapseOnClick]);
        applyLayerSelection(collapsed, drag.collapseOnClick, drag.collapseOnClick);
      }
      return;
    }
    const { delta } = computeLayerDragDelta(drag, e.clientX);
    if (Math.abs(delta) < 1e-4) return;
    try {
      const p = await invoke<Project>("move_layers", {
        ids: drag.layerIds,
        deltaSeconds: delta,
      });
      applyProject(p);
    } catch (err) {
      console.error(err);
      flashStatus("Could not move layers");
      await refresh();
    }
  }, [computeLayerDragDelta, expandGroupedIds, applyLayerSelection, applyProject, refresh, flashStatus]);

  const cancelLayerDrag = useCallback((e: ReactPointerEvent<HTMLDivElement>) => {
    const drag = layerDragRef.current;
    if (!drag) return;
    layerDragRef.current = null;
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    setSnapGuide(null);
    setLayers(prev => prev.map(layer => {
      const original = drag.startTimes.get(layer.id);
      if (original === undefined || original === layer.startTime) return layer;
      return { ...layer, startTime: original };
    }));
  }, []);

  // ── Timeline trim handles ──────────────────────────────────────────────────
  // Edge drags change the layer's timeline start/duration (and, for media, the
  // source offset) in one optimistic pass. Snapping reuses the same targets as
  // clip drags.
  const beginTrimDrag = useCallback((
    layer: Layer,
    edge: "start" | "end",
    e: ReactPointerEvent<HTMLSpanElement>,
  ) => {
    if (e.button !== 0) return;
    e.stopPropagation();
    e.preventDefault();
    if (layer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    const body = e.currentTarget.closest(".track-body");
    if (!(body instanceof HTMLElement)) return;
    // Alt = ripple trim (close the gap), Shift+Alt = roll trim (move the shared
    // boundary with the neighbouring clip). Plain drag is unchanged.
    const mode: TrimDragState["mode"] = e.altKey
      ? e.shiftKey
        ? "roll"
        : "ripple"
      : "plain";
    setSnapGuide(null);
    trimDragRef.current = {
      original: layer,
      edge,
      startX: e.clientX,
      pixelsPerSecond,
      compDuration: duration,
      moved: false,
      mode,
    };
    e.currentTarget.setPointerCapture(e.pointerId);
  }, [duration, pixelsPerSecond, flashStatus]);

  const computeTrimPreview = useCallback((
    drag: TrimDragState,
    clientX: number,
  ): { preview: Layer; delta: number; guide: number | null } => {
    const original = drag.original;
    const originalEnd = original.startTime + original.duration;
    const rawDelta = (clientX - drag.startX) / drag.pixelsPerSecond;
    const isMedia = original.layerType === "Video" || original.layerType === "Audio";
    const speed = clampSpeed(original.speed ?? 1);
    const sourceOffset = original.mediaOffset ?? 0;
    const sourceLength = isMedia ? original.mediaDuration ?? null : null;
    let edgeTime: number;
    let minTime: number;
    let maxTime: number;
    if (drag.edge === "start") {
      edgeTime = original.startTime + rawDelta;
      // The in point cannot cross the out point, and media cannot start before
      // its source in point. Source seconds are timeline seconds x speed.
      minTime = isMedia ? Math.max(0, original.startTime - sourceOffset / speed) : 0;
      maxTime = originalEnd - MIN_LAYER_DURATION;
    } else {
      edgeTime = originalEnd + rawDelta;
      minTime = original.startTime + MIN_LAYER_DURATION;
      const sourceEnd = isMedia && sourceLength !== null
        ? original.startTime + Math.max(0, sourceLength - sourceOffset) / speed
        : drag.compDuration;
      maxTime = Math.min(drag.compDuration, sourceEnd);
    }
    let snap: { delta: number; guide: number } | null = null;
    if (snapEnabled) {
      snap = findSnap(
        [edgeTime],
        new Set([original.id]),
        drag.pixelsPerSecond,
      );
      if (snap) edgeTime += snap.delta;
    }
    edgeTime = Math.max(minTime, Math.min(maxTime, edgeTime));
    let guide: number | null = null;
    if (snap && Math.abs(edgeTime - snap.guide) < 1e-6) guide = snap.guide;
    const delta = edgeTime - (drag.edge === "start" ? original.startTime : originalEnd);
    let preview: Layer;
    if (drag.edge === "start") {
      preview = {
        ...original,
        startTime: edgeTime,
        duration: original.duration - delta,
        mediaOffset: isMedia ? Math.max(0, sourceOffset + delta * speed) : original.mediaOffset,
      };
    } else {
      preview = { ...original, duration: edgeTime - original.startTime };
    }
    return { preview, delta, guide };
  }, [findSnap, snapEnabled]);

  const moveTrimDrag = useCallback((e: ReactPointerEvent<HTMLSpanElement>) => {
    const drag = trimDragRef.current;
    if (!drag) return;
    const dx = e.clientX - drag.startX;
    if (!drag.moved && Math.abs(dx) < 3) return;
    drag.moved = true;
    const { preview, guide } = computeTrimPreview(drag, e.clientX);
    setSnapGuide(guide);
    setLayers(prev => prev.map(layer => (layer.id === preview.id ? preview : layer)));
    e.preventDefault();
  }, [computeTrimPreview]);

  const endTrimDrag = useCallback(async (e: ReactPointerEvent<HTMLSpanElement>) => {
    const drag = trimDragRef.current;
    if (!drag) return;
    trimDragRef.current = null;
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    setSnapGuide(null);
    const { preview, delta } = computeTrimPreview(drag, e.clientX);
    if (!drag.moved || Math.abs(delta) < 1e-4) return;
    try {
      if (drag.mode === "ripple" || drag.mode === "roll") {
        // The command re-applies the same clamped delta on the backend and
        // shifts the neighbours; the plain preview is discarded and the
        // returned project is authoritative.
        await invoke<Project>(drag.mode === "ripple" ? "ripple_trim" : "roll_trim", {
          layerId: drag.original.id,
          edge: drag.edge,
          delta,
        });
        await refresh();
        invalidatePreview();
        audioSigRef.current = "";
        flashStatus(drag.mode === "ripple" ? "Ripple trimmed" : "Roll trimmed");
        return;
      }
      const updated = await invoke<Layer>("update_layer", { layer: preview });
      replaceLayer(updated);
      invalidatePreview();
      audioSigRef.current = "";
      await refresh();
    } catch (err) {
      console.error(err);
      flashStatus("Could not trim layer");
      await refresh();
    }
  }, [computeTrimPreview, replaceLayer, invalidatePreview, refresh, flashStatus]);

  const cancelTrimDrag = useCallback((e: ReactPointerEvent<HTMLSpanElement>) => {
    const drag = trimDragRef.current;
    if (!drag) return;
    trimDragRef.current = null;
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    setSnapGuide(null);
    setLayers(prev => prev.map(layer => (layer.id === drag.original.id ? drag.original : layer)));
  }, []);

  // Multi-selection shortcuts. Kept separate from the transport/file handler so
  // each effect only depends on what it needs.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (isTypingTarget(e.target)) return;
      // Editor shortcuts stay out of the way while a modal or menu is open.
      if (showProjectSettings || showNewProjectModal || exportOpen || fileMenuOpen) return;
      const mod = e.ctrlKey || e.metaKey;
      if (mod && e.key.toLowerCase() === "c") {
        if (selectedLayerIds.length > 0) {
          e.preventDefault();
          copySelectedLayers();
        }
        return;
      }
      if (mod && e.key.toLowerCase() === "v") {
        if (clipboardRef.current.length > 0) {
          e.preventDefault();
          void pasteLayers();
        }
        return;
      }
      if (mod && e.key.toLowerCase() === "d") {
        if (selectedLayerIds.length > 0) {
          e.preventDefault();
          void duplicateSelectedLayers();
        }
        return;
      }
      if (mod && !e.altKey && e.key.toLowerCase() === "g") {
        if (selectedLayerIds.length > 0) {
          e.preventDefault();
          if (e.shiftKey) void ungroupSelectedLayers();
          else void groupSelectedLayers();
        }
        return;
      }
      if (!mod && !e.altKey && e.key.toLowerCase() === "s") {
        e.preventDefault();
        void splitSelectedLayers();
        return;
      }
      if (!mod && (e.key === "Delete" || e.key === "Backspace")) {
        if (selectedLayerIds.length > 0) {
          e.preventDefault();
          if (e.shiftKey) void rippleDeleteSelectedLayers();
          else void deleteSelectedLayers();
        }
        return;
      }
      if (e.key === "Escape") {
        clearLayerSelection();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [
    selectedLayerIds,
    copySelectedLayers,
    pasteLayers,
    duplicateSelectedLayers,
    deleteSelectedLayers,
    rippleDeleteSelectedLayers,
    groupSelectedLayers,
    ungroupSelectedLayers,
    splitSelectedLayers,
    clearLayerSelection,
    showProjectSettings,
    showNewProjectModal,
    exportOpen,
    showAppSettings,
    fileMenuOpen,
  ]);

  const toggleLayerFlag = useCallback(async (layer: Layer, key: "visible" | "locked" | "enabled") => {
    if (layer.locked && key !== "locked") {
      flashStatus("Layer is locked");
      return;
    }
    try {
      await invoke("update_layer", { layer: { ...layer, [key]: !layer[key] } });
      await refresh();
    } catch (e) {
      console.error(e);
      flashStatus("Could not update layer");
    }
  }, [refresh, flashStatus]);

  // Optimistic layer field updates. Text typing debounces the backend call
  // so each keystroke doesn't round-trip the whole project.
  const layerSaveTimer = useRef<number | null>(null);
  const updateLayerField = useCallback((layer: Layer, patch: Partial<Layer>, debounce = false) => {
    if (layer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    const updated = { ...layer, ...patch };
    setLayers(prev => prev.map(l => (l.id === layer.id ? updated : l)));
    const send = () => {
      layerSaveTimer.current = null;
      invoke("update_layer", { layer: updated })
        .then(() => {
          // Skip the refresh if the user kept typing; the newer save will
          // refresh once it lands, avoiding a stale overwrite mid-edit.
          if (layerSaveTimer.current === null) return refresh();
          return undefined;
        })
        .catch(console.error);
    };
    if (debounce) {
      if (layerSaveTimer.current !== null) window.clearTimeout(layerSaveTimer.current);
      layerSaveTimer.current = window.setTimeout(send, 400);
    } else {
      void send();
    }
  }, [refresh, flashStatus]);

  // Update the selected layer's mask. Reads the current layer from state so
  // consecutive slider edits always build on the latest mask object. Editing a
  // control on a layer with no mask creates one and enables it: otherwise the
  // edit would be stored in a disabled mask and the layer would not change.
  const updateSelectedMask = useCallback((patch: Partial<Mask>) => {
    const layer = layers.find(l => l.id === primaryLayerId);
    if (!layer) return;
    const hadMask = layer.mask != null;
    const mask = { ...normalizeMask(layer.mask), ...patch };
    if (!hadMask && !("enabled" in patch)) mask.enabled = true;
    updateLayerField(layer, { mask });
  }, [layers, primaryLayerId, updateLayerField]);

  const setMaskPercent = useCallback((field: "x" | "y" | "w" | "h", percent: number) => {
    const patch: Partial<Mask> = {};
    patch[field] = Math.max(0, Math.min(1, percent / 100));
    updateSelectedMask(patch);
  }, [updateSelectedMask]);

  // Master output gain. The local project updates immediately; the backend
  // records it in the project file and the export mixer reads it from there.
  const applyMasterVolume = useCallback((value: number) => {
    const volume = Math.max(0, Math.min(2, value));
    setProject(p => (p ? {
      ...p,
      composition: { ...p.composition, masterVolume: volume },
    } : p));
    invoke("set_master_volume", { volume }).catch(console.error);
  }, []);

  // ── Playback speed ─────────────────────────────────────────────────────────
  // Changing the speed keeps the timeline duration where possible, but the
  // consumed source window is `duration * speed`. When that would run past the
  // media, shorten the clip so it never asks for samples past the source end.
  const setLayerSpeed = useCallback((layer: Layer, rawSpeed: number) => {
    if (layer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    if (!Number.isFinite(rawSpeed)) return;
    const speed = clampSpeed(rawSpeed);
    let nextDuration = layer.duration;
    let message = "";
    const sourceLength = layer.mediaDuration ?? null;
    const offset = layer.mediaOffset ?? 0;
    if (sourceLength !== null && sourceLength > 0) {
      const available = Math.max(0, sourceLength - offset);
      if (nextDuration * speed > available + 1e-9) {
        nextDuration = Math.max(0.05, available / speed);
        message = `Speed ${round(speed, 2)}x — clip shortened to ${round(nextDuration, 2)}s to fit source`;
      }
    }

    updateLayerField(layer, { speed, duration: nextDuration });
    // The mapped source timestamp changed, so cached frames and decoded audio
    // are stale. Re-sync the mixer if playback is running.
    invalidatePreview();
    audioSigRef.current = "";
    if (playingRef.current) {
      const clips = buildAudioClips({ id: layer.id, speed, duration: nextDuration });
      const sig = JSON.stringify(clips.map(c => [c.path, c.start, c.duration, c.offset, c.speed]));
      invoke("audio_sync", { clips })
        .then(() => { audioSigRef.current = sig; })
        .catch(() => {});
    }
    if (message) flashStatus(message);
  }, [updateLayerField, invalidatePreview, buildAudioClips, flashStatus]);

  // Set or clear one edge's clip transition. Clearing writes `null` so the
  // project behaves exactly like one created before transitions existed.
  const setTransition = useCallback((edge: "in" | "out", spec: TransitionSpec | null) => {
    const layer = layers.find(l => l.id === primaryLayerId);
    if (!layer) return;
    updateLayerField(
      layer,
      edge === "in" ? { transitionIn: spec } : { transitionOut: spec },
      true,
    );
  }, [layers, primaryLayerId, updateLayerField]);

  // Clamp a typed duration to the renderer's supported window for this layer.
  const clampTransitionDuration = useCallback((raw: number, layer: Layer) => {
    const upper = Math.min(MAX_TRANSITION_DURATION, Math.max(MIN_TRANSITION_DURATION, layer.duration));
    if (!Number.isFinite(raw)) return DEFAULT_TRANSITION_DURATION;
    return Math.min(upper, Math.max(MIN_TRANSITION_DURATION, raw));
  }, []);

  // Store the raw text while typing and only commit finite, positive values.
  // The previous implementation clamped `parseFloat("")` to the default on
  // every keystroke, so the field could not be cleared or typed into.
  const changeTransitionDuration = useCallback((
    edge: "in" | "out",
    layer: Layer,
    current: TransitionSpec,
    raw: string,
  ) => {
    setTransitionDraft({ layerId: layer.id, edge, value: raw });
    const parsed = parseFloat(raw);
    if (Number.isFinite(parsed) && parsed > 0) {
      setTransition(edge, { ...current, duration: clampTransitionDuration(parsed, layer) });
    }
  }, [setTransition, clampTransitionDuration]);

  // ── Source trimming ────────────────────────────────────────────────────────
  // Move the source in/out window of a media layer. The backend clamps the
  // request to the source length and returns the updated layer.
  const setLayerTrim = useCallback(async (layer: Layer, offset: number, duration: number) => {
    if (layer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    try {
      const updated = await invoke<Layer>("set_layer_trim", {
        layerId: layer.id,
        offset,
        duration,
      });
      setLayers(prev => prev.map(l => (l.id === updated.id ? updated : l)));
      // Trimmed layers need fresh preview frames and re-decoded audio.
      frameCacheRef.current.clear();
      lastFrameRef.current = -1;
      previewSeqRef.current += 1;
      audioSigRef.current = "";
      await refresh();
    } catch (e) {
      console.error(e);
      flashStatus("Could not trim layer");
    }
  }, [refresh, flashStatus]);

  // Changing the source in point keeps the current out point where possible.
  const trimSourceIn = useCallback((layer: Layer, value: number) => {
    if (!Number.isFinite(value)) return;
    const speed = clampSpeed(layer.speed ?? 1);
    const sourceLength = layer.mediaDuration ?? null;
    const currentOut = (layer.mediaOffset ?? 0) + layer.duration * speed;
    let offset = Math.max(0, value);
    if (sourceLength !== null) offset = Math.min(offset, Math.max(0, sourceLength - 0.05 * speed));
    let out = Math.max(currentOut, offset + 0.05 * speed);
    if (sourceLength !== null) out = Math.min(out, sourceLength);
    // `duration` is timeline seconds; the source window is `duration * speed`.
    void setLayerTrim(layer, offset, Math.max(0.05, (out - offset) / speed));
  }, [setLayerTrim]);

  const trimSourceOut = useCallback((layer: Layer, value: number) => {
    if (!Number.isFinite(value)) return;
    const speed = clampSpeed(layer.speed ?? 1);
    const sourceLength = layer.mediaDuration ?? null;
    const offset = layer.mediaOffset ?? 0;
    let out = Math.max(0, value);
    if (sourceLength !== null) out = Math.min(out, sourceLength);
    out = Math.max(out, offset + 0.05 * speed);
    void setLayerTrim(layer, offset, (out - offset) / speed);
  }, [setLayerTrim]);

  const trimFieldValue = (layerId: string, field: "in" | "out", current: number): string => {
    if (trimDraft && trimDraft.layerId === layerId && trimDraft.field === field) {
      return trimDraft.value;
    }
    return round(current, 2);
  };

  const commitTrimDraft = (layer: Layer, field: "in" | "out") => {
    const draft = trimDraft;
    setTrimDraft(null);
    if (!draft || draft.layerId !== layer.id || draft.field !== field) return;
    const value = parseFloat(draft.value);
    if (field === "in") trimSourceIn(layer, value);
    else trimSourceOut(layer, value);
  };

  const addKeyframe = useCallback(async (property: AnimProperty) => {
    if (!primaryLayerId || !transform || !selectedLayer) return;
    if (selectedLayer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    // Keyframes are layer-local; the playhead is timeline time.
    const time = localTimeFor(selectedLayer, currentFrame / fps);
    const args: Record<string, unknown> = {
      layerId: primaryLayerId,
      property,
      time,
      x: property === "position" ? transform.x
        : property === "scale" ? transform.scaleX
        : property === "rotation" ? transform.rotation
        : transform.opacity,
      easing: "Linear",
    };
    if (property === "position") args.y = transform.y;
    if (property === "scale") args.y = transform.scaleY;
    try {
      await invoke("add_keyframe", args);
      await refresh();
      flashStatus(`Keyframe @ ${frameToTimecode(currentFrame, fps)}`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not add keyframe");
    }
  }, [primaryLayerId, transform, currentFrame, fps, selectedLayer, refresh, flashStatus]);

  // ── Timeline keyframe drag ────────────────────────────────────────────────
  // A marker stands for every keyframe sharing one layer-local time, so a drag
  // moves the whole column in a single history step. The preview lives in the
  // ref until release; the project is only touched once.
  const kfDragRef = useRef<{
    layerId: string;
    from: number;
    to: number;
    startX: number;
    pxPerSecond: number;
  } | null>(null);
  const [kfDrag, setKfDrag] = useState<{ layerId: string; from: number; to: number } | null>(null);

  const beginKeyframeDrag = useCallback((
    event: ReactPointerEvent<HTMLSpanElement>,
    layer: Layer,
    time: number,
  ) => {
    if (layer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    event.preventDefault();
    event.stopPropagation();
    const pxPerSecond = Math.max(1e-6, timeToPx(1) - timeToPx(0));
    kfDragRef.current = {
      layerId: layer.id,
      from: time,
      to: time,
      startX: event.clientX,
      pxPerSecond,
    };
    setKfDrag({ layerId: layer.id, from: time, to: time });
  }, [timeToPx, flashStatus]);

  const finishKeyframeDrag = useCallback(async () => {
    const drag = kfDragRef.current;
    kfDragRef.current = null;
    setKfDrag(null);
    if (!drag || Math.abs(drag.to - drag.from) < 1e-4) return;
    try {
      await invoke("move_keyframes", {
        layerId: drag.layerId,
        from: drag.from,
        to: drag.to,
      });
      await refresh();
      flashStatus(`Keyframe moved to ${round(drag.to, 2)}s`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not move keyframe");
    }
  }, [refresh, flashStatus]);

  const draggingKeyframe = kfDrag !== null;
  useEffect(() => {
    if (!draggingKeyframe) return;
    const onMove = (event: PointerEvent) => {
      const drag = kfDragRef.current;
      if (!drag) return;
      const delta = (event.clientX - drag.startX) / drag.pxPerSecond;
      // Snap to whole frames and stay inside the clip.
      const to = Math.max(0, Math.round((drag.from + delta) * fps) / fps);
      drag.to = to;
      setKfDrag({ layerId: drag.layerId, from: drag.from, to });
    };
    const onUp = () => { void finishKeyframeDrag(); };
    window.addEventListener("pointermove", onMove);
    window.addEventListener("pointerup", onUp);
    window.addEventListener("pointercancel", onUp);
    return () => {
      window.removeEventListener("pointermove", onMove);
      window.removeEventListener("pointerup", onUp);
      window.removeEventListener("pointercancel", onUp);
    };
  }, [draggingKeyframe, fps, finishKeyframeDrag]);

  const removeKeyframesAt = useCallback(async (layer: Layer, time: number) => {
    if (layer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    try {
      const paramTargets = Object.keys(layer.animation.params ?? {});
      await Promise.all([
        ...(["position", "scale", "rotation", "opacity"] as AnimProperty[]).map(property =>
          invoke("remove_keyframe", { layerId: layer.id, property, time })
        ),
        ...paramTargets.map(property =>
          invoke("remove_keyframe", { layerId: layer.id, property, time })
        ),
      ]);
      await refresh();
    } catch (e) {
      console.error(e);
    }
  }, [refresh, flashStatus]);

  const updateKeyframe = useCallback(async (
    layer: Layer,
    property: AnimProperty,
    time: number,
    patch: KeyframePatch,
  ) => {
    if (layer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    try {
      await invoke("update_keyframe", {
        layerId: layer.id,
        property,
        time,
        ...patch,
      });
      await refresh();
    } catch (e) {
      console.error(e);
      flashStatus("Could not update keyframe");
    }
  }, [refresh, flashStatus]);

  const removeKeyframe = useCallback(async (layer: Layer, property: AnimProperty, time: number) => {
    if (layer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    try {
      await invoke("remove_keyframe", { layerId: layer.id, property, time });
      await refresh();
    } catch (e) {
      console.error(e);
    }
  }, [refresh, flashStatus]);

  // ── Generic parameter keyframes (volume, effect params) ────────────────────
  // The target strings match the Rust convention: `volume`,
  // `effect:<effectId>:<param>` for project effects applied to this layer, and
  // `layerEffect:<effectId>:<param>` for effects attached to the layer.
  const paramTargetFor = useCallback((effectId: string, key: string): string => {
    return effectScope === "layer"
      ? `layerEffect:${effectId}:${key}`
      : `effect:${effectId}:${key}`;
  }, [effectScope]);

  const paramKeyframesOf = useCallback((layer: Layer, target: string) => {
    return layer.animation?.params?.[target] ?? [];
  }, []);

  const paramAnimated = useCallback((layer: Layer, target: string): boolean => {
    return paramKeyframesOf(layer, target).length > 0;
  }, [paramKeyframesOf]);

  // Keyframe under the playhead for `target`. Times are layer-local.
  const paramKeyframeActive = useCallback((layer: Layer, target: string): boolean => {
    const time = localTimeFor(layer, currentFrame / fps);
    return paramKeyframesOf(layer, target).some(k => Math.abs(k.time - time) < 1e-4);
  }, [currentFrame, fps, paramKeyframesOf]);

  // Slider drags on an animated parameter are staged here and written as one
  // keyframe on release, so a drag adds a single undo step instead of one per
  // pixel. Static parameters bypass this and update live.
  const [paramDraft, setParamDraft] = useState<Record<string, number>>({});
  const paramDraftKey = (layer: Layer, target: string) => `${layer.id}|${target}`;

  useEffect(() => {
    // A draft belongs to one playhead position; moving the playhead or
    // changing selection abandons it rather than writing the wrong keyframe.
    setParamDraft({});
  }, [primaryLayerId, currentFrame, fps]);

  // Value shown in the inspector: staged drag, then the evaluated curve, then
  // the static field.
  const paramValueFor = useCallback((layer: Layer, target: string, fallback: number): number => {
    const draft = paramDraft[paramDraftKey(layer, target)];
    if (draft !== undefined) return draft;
    const evaluated = paramValues[target];
    if (evaluated !== undefined && paramAnimated(layer, target)) return evaluated;
    return fallback;
  }, [paramDraft, paramValues, paramAnimated]);

  const stageParam = useCallback((layer: Layer, target: string, value: number) => {
    setParamDraft(draft => ({ ...draft, [paramDraftKey(layer, target)]: value }));
  }, []);

  const commitStagedParam = useCallback(async (layer: Layer, target: string) => {
    const key = paramDraftKey(layer, target);
    const value = paramDraft[key];
    if (value === undefined) return;
    setParamDraft(draft => {
      const next = { ...draft };
      delete next[key];
      return next;
    });
    if (!paramAnimated(layer, target) || layer.locked) return;
    try {
      await invoke("add_keyframe", {
        layerId: layer.id,
        property: target,
        time: localTimeFor(layer, currentFrame / fps),
        x: value,
        easing: "Linear",
      });
      await refresh();
    } catch (e) {
      console.error(e);
      flashStatus("Could not update keyframe");
    }
  }, [paramDraft, paramAnimated, currentFrame, fps, refresh, flashStatus]);

  const toggleParamKeyframe = useCallback(async (layer: Layer, target: string, value: number) => {
    if (layer.locked) {
      flashStatus("Layer is locked");
      return;
    }
    const time = localTimeFor(layer, currentFrame / fps);
    const existing = paramKeyframesOf(layer, target).find(
      k => Math.abs(k.time - time) < 1e-4,
    );
    try {
      if (existing) {
        await invoke("remove_keyframe", { layerId: layer.id, property: target, time });
        flashStatus("Keyframe removed");
      } else {
        await invoke("add_keyframe", {
          layerId: layer.id,
          property: target,
          time,
          x: value,
          easing: "Linear",
        });
        flashStatus(`Keyframe @ ${frameToTimecode(currentFrame, fps)}`);
      }
      await refresh();
    } catch (e) {
      console.error(e);
      flashStatus("Could not update keyframe");
    }
  }, [currentFrame, fps, paramKeyframesOf, refresh, flashStatus]);

  // ── Effect operations ──────────────────────────────────────────────────────
  const applyEffect = useCallback(async (effectName: string) => {
    if (effectScope === "layer") {
      if (!selectedLayer) {
        flashStatus("Select a layer first");
        return;
      }
      if (selectedLayer.locked) {
        flashStatus("Layer is locked");
        return;
      }
      try {
        const updated = await invoke<Layer>("apply_layer_effect", {
          layerId: selectedLayer.id,
          effectName,
        });
        replaceLayer(updated);
        invalidatePreview();
        flashStatus(`Applied ${effectName} to ${selectedLayer.name}`);
      } catch (e) {
        console.error(e);
        flashStatus("Could not apply layer effect");
      }
      return;
    }

    try {
      const effects = await invoke<ActiveEffect[]>("apply_effect", { effectName });
      invalidatePreview();
      setProject(p => (p ? { ...p, effects } : p));
      flashStatus(`Applied ${effectName}`);
    } catch (e) {
      console.error(e);
      flashStatus("Could not apply effect");
    }
  }, [effectScope, selectedLayer, replaceLayer, invalidatePreview, flashStatus]);

  const toggleEffect = useCallback(async (effectId: string) => {
    if (effectScope === "layer") {
      if (!selectedLayer) return;
      if (selectedLayer.locked) {
        flashStatus("Layer is locked");
        return;
      }
      try {
        const updated = await invoke<Layer>("toggle_layer_effect", {
          layerId: selectedLayer.id,
          effectId,
        });
        replaceLayer(updated);
        invalidatePreview();
      } catch (e) {
        console.error(e);
        flashStatus("Could not toggle layer effect");
      }
      return;
    }

    try {
      const effects = await invoke<ActiveEffect[]>("toggle_effect", { effectId });
      invalidatePreview();
      setProject(p => (p ? { ...p, effects } : p));
    } catch (e) {
      console.error(e);
    }
  }, [effectScope, selectedLayer, replaceLayer, invalidatePreview, flashStatus]);

  const removeEffect = useCallback(async (effectId: string) => {
    if (effectScope === "layer") {
      if (!selectedLayer) return;
      if (selectedLayer.locked) {
        flashStatus("Layer is locked");
        return;
      }
      try {
        const updated = await invoke<Layer>("remove_layer_effect", {
          layerId: selectedLayer.id,
          effectId,
        });
        replaceLayer(updated);
        invalidatePreview();
      } catch (e) {
        console.error(e);
        flashStatus("Could not remove layer effect");
      }
      return;
    }

    try {
      const effects = await invoke<ActiveEffect[]>("remove_effect", { effectId });
      invalidatePreview();
      setProject(p => (p ? { ...p, effects } : p));
    } catch (e) {
      console.error(e);
    }
  }, [effectScope, selectedLayer, replaceLayer, invalidatePreview, flashStatus]);

  const moveEffect = useCallback(async (effectId: string, delta: number) => {
    if (effectScope === "layer") {
      if (!selectedLayer) return;
      if (selectedLayer.locked) {
        flashStatus("Layer is locked");
        return;
      }
      try {
        const updated = await invoke<Layer>("move_layer_effect", {
          layerId: selectedLayer.id,
          effectId,
          delta,
        });
        replaceLayer(updated);
        invalidatePreview();
      } catch (e) {
        console.error(e);
        flashStatus("Could not reorder layer effect");
      }
      return;
    }

    try {
      const effects = await invoke<ActiveEffect[]>("move_effect", { effectId, delta });
      invalidatePreview();
      setProject(p => (p ? { ...p, effects } : p));
    } catch (e) {
      console.error(e);
      flashStatus("Could not reorder effect");
    }
  }, [effectScope, selectedLayer, replaceLayer, invalidatePreview, flashStatus]);

  const duplicateEffect = useCallback(async (effectId: string) => {
    if (effectScope === "layer") {
      if (!selectedLayer) return;
      if (selectedLayer.locked) {
        flashStatus("Layer is locked");
        return;
      }
      try {
        const updated = await invoke<Layer>("duplicate_layer_effect", {
          layerId: selectedLayer.id,
          effectId,
        });
        replaceLayer(updated);
        invalidatePreview();
      } catch (e) {
        console.error(e);
        flashStatus("Could not duplicate layer effect");
      }
      return;
    }

    try {
      const effects = await invoke<ActiveEffect[]>("duplicate_effect", { effectId });
      invalidatePreview();
      setProject(p => (p ? { ...p, effects } : p));
    } catch (e) {
      console.error(e);
      flashStatus("Could not duplicate effect");
    }
  }, [effectScope, selectedLayer, replaceLayer, invalidatePreview, flashStatus]);

  const toggleEffectFavorite = useCallback((name: string) => {
    setEffectFavorites(prev => {
      const next = prev.includes(name) ? prev.filter(f => f !== name) : [...prev, name];
      localStorage.setItem("openflow.effect-favorites", JSON.stringify(next));
      return next;
    });
  }, []);

  const setEffectParam = useCallback(async (effectId: string, key: string, value: number) => {
    if (effectScope === "layer") {
      if (!selectedLayer) return;
      if (selectedLayer.locked) {
        flashStatus("Layer is locked");
        return;
      }
      const layerId = selectedLayer.id;
      // Optimistically update local layer state while the backend persists.
      const patch = (layer: Layer): Layer =>
        layer.id === layerId
          ? {
              ...layer,
              effects: (layer.effects ?? []).map(e =>
                e.id === effectId
                  ? { ...e, params: { ...e.params, [key]: value } }
                  : e
              ),
            }
          : layer;
      setLayers(prev => prev.map(patch));
      setProject(p => (p ? patchActiveLayers(p, ls => ls.map(patch)) : p));
      try {
        const updated = await invoke<Layer>("set_layer_effect_param", {
          layerId,
          effectId,
          key,
          value,
        });
        replaceLayer(updated);
        invalidatePreview();
      } catch (e) {
        console.error(e);
      }
      return;
    }

    // Optimistic update of local project state.
    setProject(p => {
      if (!p) return p;
      return {
        ...p,
        effects: p.effects.map(e =>
          e.id === effectId
            ? { ...e, params: { ...e.params, [key]: value } }
            : e
        ),
      };
    });
    try {
      const effects = await invoke<ActiveEffect[]>("set_effect_param", { effectId, key, value });
      invalidatePreview();
      setProject(p => (p ? { ...p, effects } : p));
    } catch (e) {
      console.error(e);
    }
  }, [effectScope, selectedLayer, replaceLayer, invalidatePreview, patchActiveLayers]);

  // Text parameters currently carry curve data (`"x,y;x,y;..."`). The write
  // path mirrors setEffectParam: optimistic local update, then persist.
  const setEffectTextParam = useCallback(async (effectId: string, key: string, value: string) => {
    if (effectScope === "layer") {
      if (!selectedLayer) return;
      if (selectedLayer.locked) {
        flashStatus("Layer is locked");
        return;
      }
      const layerId = selectedLayer.id;
      const patch = (layer: Layer): Layer =>
        layer.id === layerId
          ? {
              ...layer,
              effects: (layer.effects ?? []).map(e =>
                e.id === effectId
                  ? { ...e, params: { ...e.params, [key]: value } }
                  : e
              ),
            }
          : layer;
      setLayers(prev => prev.map(patch));
      setProject(p => (p ? patchActiveLayers(p, ls => ls.map(patch)) : p));
      try {
        const updated = await invoke<Layer>("set_layer_effect_text_param", {
          layerId,
          effectId,
          key,
          value,
        });
        replaceLayer(updated);
        invalidatePreview();
      } catch (e) {
        console.error(e);
        flashStatus("Could not update curve");
      }
      return;
    }

    setProject(p => {
      if (!p) return p;
      return {
        ...p,
        effects: p.effects.map(e =>
          e.id === effectId
            ? { ...e, params: { ...e.params, [key]: value } }
            : e
        ),
      };
    });
    try {
      const effects = await invoke<ActiveEffect[]>("set_effect_text_param", {
        effectId,
        key,
        value,
      });
      invalidatePreview();
      setProject(p => (p ? { ...p, effects } : p));
    } catch (e) {
      console.error(e);
      flashStatus("Could not update curve");
    }
  }, [effectScope, selectedLayer, replaceLayer, invalidatePreview, patchActiveLayers, flashStatus]);

  // Pick a `.cube` file and store its path as the LUT effect's text parameter.
  const chooseLut = useCallback(async (effectId: string) => {
    try {
      const path = await invoke<string | null>("choose_lut_path");
      if (path) await setEffectTextParam(effectId, "path", path);
    } catch (e) {
      console.error(e);
      flashStatus("Could not open LUT");
    }
  }, [setEffectTextParam, flashStatus]);

  // ── Timeline ruler ─────────────────────────────────────────────────────────
  // The ruler and the tracks share the same left origin, so a pointer position
  // converts through the same px → time helper used for clip geometry.
  const scrubRuler = useCallback((clientX: number, element: HTMLElement) => {
    const rect = element.getBoundingClientRect();
    const time = Math.min(duration, Math.max(0, pxToTime(clientX - rect.left - TRACK_GUTTER_PX)));
    seekToFrame(time * fps);
    // Audible scrubbing: play a short local burst at the dragged time. Skip it
    // while normal playback is running and throttle so a fast drag does not
    // flood the backend. Fire-and-forget so the drag stays responsive.
    if (!playingRef.current) {
      const now = performance.now();
      // Time-based throttle only: checking the time delta as well would bypass
      // the limit on fast drags (one pointer event moves far more than 50 ms)
      // and flood the audio thread with overlapping bursts.
      if (now - scrubAudioRef.current >= 80) {
        scrubAudioRef.current = now;
        invoke("audio_scrub", { time }).catch(() => {});
      }
    }
  }, [pxToTime, duration, fps, seekToFrame]);

  const onRulerPointerDown = useCallback((e: ReactPointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    pauseBackend();
    scrubRuler(e.clientX, e.currentTarget);
  }, [pauseBackend, scrubRuler]);

  const onRulerPointerMove = useCallback((e: ReactPointerEvent<HTMLDivElement>) => {
    if ((e.buttons & 1) === 0) return;
    scrubRuler(e.clientX, e.currentTarget);
  }, [scrubRuler]);

  const onRulerPointerUp = useCallback((e: ReactPointerEvent<HTMLDivElement>) => {
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
  }, []);

  // Adaptive ruler density: at least ~44px between labels, chosen from the
  // 1/2/5 sequence. Labels are mm:ss, so the step never goes below one second.
  const rulerStep = Math.max(1, niceRulerStep(44 / Math.max(pixelsPerSecond, 1e-6)));
  const rulerMarks: number[] = [];
  {
    const first = Math.floor(clampedScrollTime / rulerStep) * rulerStep;
    const last = clampedScrollTime + visibleDuration;
    for (
      let s = first;
      s <= last + rulerStep * 1e-6 && rulerMarks.length < 400;
      s += rulerStep
    ) {
      if (s < -1e-9 || s > duration + 1e-9) continue;
      rulerMarks.push(Math.round(s * 1e6) / 1e6);
    }
  }
  // Minor ticks subdivided five ways between the labels, drawn as the thin
  // ruler comb AbsentMotion uses. Positions already carrying a label are
  // skipped so majors keep their longer tick.
  const rulerMinors: number[] = [];
  {
    const first = Math.floor(clampedScrollTime / rulerStep) * rulerStep;
    const last = clampedScrollTime + visibleDuration;
    for (
      let s = first;
      s <= last + 1e-6 && rulerMinors.length < 600;
      s += rulerStep / 5
    ) {
      const rounded = Math.round(s * 1e6) / 1e6;
      if (rounded < 0 || rounded > duration) continue;
      const frac = rounded / rulerStep;
      if (Math.abs(frac - Math.round(frac)) < 1e-6) continue;
      rulerMinors.push(rounded);
    }
  }

  const filteredLayers = layers.filter(l =>
    l.name.toLowerCase().includes(projectFilter.toLowerCase())
  );
  // Both panels show the newest layer first; shift ranges follow that order.
  const layerOrder = layers.slice().reverse();
  const projectLayers = filteredLayers.slice().reverse();
  const timelineIds = layerOrder.map(layer => layer.id);
  const projectIds = projectLayers.map(layer => layer.id);
  const selectedIdSet = new Set(selectedLayerIds);
  const missingMediaById = new Map(missingMedia.map(entry => [entry.layerId, entry]));
  const missingIds = new Set(missingMedia.map(entry => entry.layerId));
  const allSelectedLocked =
    selectedLayerIds.length > 0 &&
    selectedLayerIds.every(id => layers.find(layer => layer.id === id)?.locked === true);

  const toolBtn = (tool: Tool, label: string, icon: ReactNode) => (
    <button
      key={tool}
      className={`tool-btn ${activeTool === tool ? "active" : ""}`}
      title={label}
      onClick={() => setActiveTool(tool)}
    >
      {icon}
    </button>
  );

  const appSettingsModal = showAppSettings ? (
    <div className="modal-backdrop" onClick={() => setShowAppSettings(false)}>
      <div className="modal settings-modal" onClick={e => e.stopPropagation()}>
        <div className="modal-header">
          <span>Settings</span>
          <button className="modal-close" onClick={() => setShowAppSettings(false)} aria-label="Close settings"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round"><path d="M6 6l12 12M18 6 6 18"/></svg></button>
        </div>
        <div className="modal-body">
          <div className="np-section">
            <label className="np-label">Appearance</label>
            <div className="settings-choice-row">
              {(["dark", "light", "system"] as ThemeMode[]).map(mode => (
                <button
                  key={mode}
                  type="button"
                  className={`np-preset-btn ${themeMode === mode ? "active" : ""}`}
                  onClick={() => chooseTheme(mode)}
                >
                  {mode === "dark" ? "Dark" : mode === "light" ? "Light" : "System"}
                </button>
              ))}
            </div>
            <p className="settings-note">Theme follows your choice now and is saved for next launch.</p>
          </div>

          <div className="np-section">
            <label className="np-label">Default Export Settings</label>
            <div className="np-grid settings-grid">
              <div className="np-field">
                <label>Quality</label>
                <select className="np-select" value={exportQuality} onChange={e => chooseExportQuality(e.target.value as ExportQuality)}>
                  {(Object.keys(EXPORT_QUALITY) as ExportQuality[]).map(q => (
                    <option key={q} value={q}>{EXPORT_QUALITY[q].label}</option>
                  ))}
                </select>
              </div>
              <div className="np-field">
                <label>Scale</label>
                <select className="np-select" value={String(exportScale)} onChange={e => chooseExportScale(Number(e.target.value))}>
                  <option value="1">100% (full)</option>
                  <option value="0.75">75%</option>
                  <option value="0.5">50%</option>
                  <option value="0.25">25%</option>
                </select>
              </div>
              <div className="np-field">
                <label>Codec</label>
                <select className="np-select" value={exportCodec} onChange={e => chooseExportCodec(e.target.value as ExportCodec)}>
                  <option value="h264">H.264</option>
                  <option value="hevc">HEVC (H.265)</option>
                </select>
              </div>
              <div className="np-field">
                <label>Frame rate</label>
                <select className="np-select" value={exportFps} onChange={e => chooseExportFps(e.target.value as ExportFpsChoice)}>
                  <option value="project">Project ({fps} fps)</option>
                  <option value="24">24 fps</option>
                  <option value="25">25 fps</option>
                  <option value="30">30 fps</option>
                  <option value="50">50 fps</option>
                  <option value="60">60 fps</option>
                  <option value="custom">Custom…</option>
                </select>
              </div>
            </div>
            {exportFps === "custom" && (
              <div className="np-field">
                <label>Custom FPS</label>
                <input className="np-input np-duration" type="number" min={EXPORT_MIN_FPS} max={EXPORT_MAX_FPS} value={exportFpsCustom} onChange={e => chooseExportFpsCustom(e.target.value)} placeholder={`e.g. ${fps}`} />
              </div>
            )}
            <label className="settings-check">
              <input type="checkbox" checked={exportAudio} onChange={e => chooseExportAudio(e.target.checked)} />
              <span>Include audio by default</span>
            </label>
            <p className="settings-note">These defaults are used when you open Export. Bitrate and per-export output path stay per export.</p>
          </div>
        </div>
        <div className="modal-footer settings-footer">
          <button className="btn-ghost danger" onClick={resetAppSettings}>Reset to defaults</button>
          <div style={{ flex: 1 }} />
          <button className="btn-primary" onClick={() => setShowAppSettings(false)}>Done</button>
        </div>
      </div>
    </div>
  ) : null;

  // ── Splash ─────────────────────────────────────────────────────────────────
  if (!project) {
    return (
      <div className={`app ${resolvedTheme}`}>
        <div className="splash-screen">
          {dragActive && (
            <div className="splash-drop-overlay">
              <div className="splash-drop-hint">
                <span className="drop-icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round"><path d="M12 3v12"/><path d="M7 11l5 5 5-5"/><path d="M5 19h14"/></svg></span>
                <strong>Drop a project to open it</strong>
              </div>
            </div>
          )}
          {status && <div className="splash-status status-flash">{status}</div>}
          {appSettingsModal}
          <div className="splash-hero">
            <div className="splash-logo">
              <span className="splash-mark" aria-hidden="true"><span /><span /><span /></span>
              <div className="splash-wordmark">
                <span className="splash-title">OpenFlow</span>
                <span className="splash-kicker">Motion compositing</span>
              </div>
            </div>
            <p className="splash-sub">A desktop editor for motion, effects, and finishing.</p>
            <div className="splash-actions">
              <button className="btn-primary" onClick={requestNewProject} disabled={busy}>
                New project
              </button>
              <button className="btn-secondary" onClick={openProject} disabled={busy}>
                Open project
              </button>
              {autosave && (
                <button
                  className="btn-ghost splash-restore"
                  onClick={restoreAutosave}
                  disabled={busy}
                  title={`Autosaved ${new Date(autosave.savedAt).toLocaleString()}`}
                >
                  Restore "{autosave.projectName}"
                </button>
              )}
            </div>
            <div className="splash-hero-foot">
              <button className="splash-settings-link" onClick={openAppSettings} type="button">
                <IconGear />
                <span>Settings</span>
                <span className="splash-settings-meta">{themeMode === "system" ? "System theme" : themeMode === "dark" ? "Dark theme" : "Light theme"} / {exportCodec === "hevc" ? "HEVC" : "H.264"} / {Math.round(exportScale * 100)}%</span>
              </button>
              <div className="splash-meta">
                <span>v0.1.0</span>
                <span className="splash-meta-dot" aria-hidden="true" />
                <span>Tauri 2.0 / React / wgpu</span>
              </div>
            </div>
          </div>

          <aside className="workbench">
            <div className="workbench-head">
              <span className="workbench-title">Your workbench</span>
              <div className="workbench-tools">
                <button
                  className="workbench-tool"
                  title="Add every .ofproj in a folder"
                  disabled={workbenchScanning}
                  onClick={() => void addRecentFolder()}
                >
                  {workbenchScanning ? "Scanning..." : "Add folder"}
                </button>
                <button
                  className="workbench-tool"
                  title="Rescan saved projects and drop missing files"
                  onClick={() => {
                    void refreshRecent();
                    flashStatus("Workbench refreshed");
                  }}
                >
                  Refresh
                </button>
                <span className="workbench-count">
                  {recentProjects.length}{" "}
                  {recentProjects.length === 1 ? "project" : "projects"}
                </span>
              </div>
            </div>
            <div className="workbench-list">
              {recentProjects.map((entry, index) => {
                const editing = editingRecentPath === entry.path;
                return (
                  <div
                    key={entry.path}
                    className={`workbench-item ${editing ? "editing" : ""}`}
                  >
                    <div
                      className="workbench-row"
                      onClick={() => { if (!editing) void openRecent(entry); }}
                      onKeyDown={e => {
                        if (editing) return;
                        if (e.key === "Enter" || e.key === " ") {
                          e.preventDefault();
                          void openRecent(entry);
                        }
                      }}
                      role={editing ? undefined : "button"}
                      tabIndex={editing ? -1 : 0}
                      title={entry.path}
                    >
                      <span className="workbench-index">
                        {String(index + 1).padStart(2, "0")}
                      </span>
                      <div className="workbench-info">
                        <div className="workbench-name-row">
                          {editing ? (
                            <input
                              className="workbench-name-input"
                              value={recentNameDraft}
                              onChange={e => setRecentNameDraft(e.target.value)}
                              onClick={e => e.stopPropagation()}
                              onBlur={() => void commitRenameRecent()}
                              onKeyDown={e => {
                                if (e.key === "Enter") {
                                  e.preventDefault();
                                  e.currentTarget.blur();
                                } else if (e.key === "Escape") {
                                  e.preventDefault();
                                  cancelRenameRecent();
                                }
                              }}
                              onFocus={e => e.currentTarget.select()}
                              maxLength={80}
                              spellCheck={false}
                              autoFocus
                            />
                          ) : (
                            <span
                              className="workbench-name"
                              onDoubleClick={e => {
                                e.stopPropagation();
                                beginRenameRecent(entry);
                              }}
                            >
                              {entry.name}
                            </span>
                          )}
                        </div>
                        <div className="workbench-meta">
                          {entry.width}p · {formatFps(entry.fps)} FPS · {aspectLabel(entry.width, entry.height)}
                        </div>
                      </div>
                      <div className="workbench-thumb">
                        {entry.thumbnail ? (
                          <img src={entry.thumbnail} alt="" draggable={false} />
                        ) : (
                          <span className="workbench-thumb-placeholder">◆</span>
                        )}
                      </div>
                    </div>
                    <div className="workbench-actions">
                      {!editing && (
                        <button
                          className="workbench-action"
                          aria-label="Rename project"
                          title="Rename project"
                          onClick={e => {
                            e.stopPropagation();
                            beginRenameRecent(entry);
                          }}
                        >
                          ✎
                        </button>
                      )}
                      <button
                        className="workbench-action"
                        aria-label="Show in Explorer"
                        title="Show in Explorer"
                        onClick={e => {
                          e.stopPropagation();
                          void revealRecent(entry);
                        }}
                      >
                        📁
                      </button>
                      {!editing && (
                        <button
                          className="workbench-action remove"
                          aria-label="Remove from workbench"
                          title="Remove from workbench"
                          onClick={e => {
                            e.stopPropagation();
                            void removeRecent(entry);
                          }}
                        >
                          ✕
                        </button>
                      )}
                    </div>
                  </div>
                );
              })}
              {recentLoading && recentProjects.length === 0 && (
                <div className="workbench-empty">
                  <p>Loading projects…</p>
                </div>
              )}
              {!recentLoading && recentProjects.length === 0 && (
                <div className="workbench-empty">
                  <span>◇</span>
                  <p>No saved projects yet.</p>
                  <small>Save a project and it will appear here.</small>
                </div>
              )}
            </div>
            {workbenchUndo && (
              <div className="workbench-undo">
                <span className="workbench-undo-text">Removed "{workbenchUndo.name}"</span>
                <button className="workbench-tool" onClick={() => void undoRemoveRecent()}>
                  Undo
                </button>
                <button
                  className="workbench-tool ghost"
                  onClick={() => setWorkbenchUndo(null)}
                >
                  Dismiss
                </button>
              </div>
            )}
            <p className="workbench-hint">
              Click a project to open it · double-click the name to rename
            </p>
          </aside>

          {/* ── New Project Modal ── */}
          {showNewProjectModal && (
            <div className="modal-backdrop" onClick={() => setShowNewProjectModal(false)}>
              <div className="modal new-proj-modal" onClick={e => e.stopPropagation()}>
                <div className="modal-header">
                  <span>New Project</span>
                  <button className="modal-close" onClick={() => setShowNewProjectModal(false)} aria-label="Close"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round"><path d="M6 6l12 12M18 6 6 18"/></svg></button>
                </div>
                <div className="modal-body">
                  <div className="np-section">
                    <label className="np-label">Preset</label>
                    <div className="np-presets">
                      {PRESETS.map(p => (
                        <button
                          key={p.key}
                          className={`np-preset-btn ${newProjPreset === p.key ? "active" : ""}`}
                          onClick={() => {
                            setNewProjPreset(p.key);
                            if (p.key !== "custom") {
                              setNewProjWidth(String(p.w));
                              setNewProjHeight(String(p.h));
                            }
                          }}
                        >
                          {p.label}
                        </button>
                      ))}
                    </div>
                  </div>
                  <div className="np-grid">
                    <div className="np-field">
                      <label>Resolution (px)</label>
                      <div className="np-row">
                        <input type="number" min={1} max={7680} value={newProjWidth}
                          onChange={e => setNewProjWidth(e.target.value)}
                          disabled={newProjPreset !== "custom"}
                          className="np-input" />
                        <span className="np-sep">×</span>
                        <input type="number" min={1} max={4320} value={newProjHeight}
                          onChange={e => setNewProjHeight(e.target.value)}
                          disabled={newProjPreset !== "custom"}
                          className="np-input" />
                      </div>
                    </div>
                    <div className="np-field">
                      <label>Frame Rate</label>
                      <select value={newProjFps} onChange={e => setNewProjFps(e.target.value)} className="np-select">
                        {FPS_OPTIONS.map(f => (
                          <option key={f} value={f}>{f} fps</option>
                        ))}
                      </select>
                    </div>
                    <div className="np-field">
                      <label>Duration (s)</label>
                      <input type="number" min={0.5} max={9999} step={0.5} value={newProjDuration}
                        onChange={e => setNewProjDuration(e.target.value)}
                        className="np-input np-duration" />
                    </div>
                  </div>
                  <div className="np-preview">
                    <span>{newProjWidth} × {newProjHeight}</span>
                    <span>·</span>
                    <span>{newProjFps} fps</span>
                    <span>·</span>
                    <span>{newProjDuration}s</span>
                    <span>·</span>
                    <span>{Math.round(parseInt(newProjWidth) * parseInt(newProjHeight) / 1e6 * 10) / 10} MP</span>
                  </div>
                </div>
                <div className="modal-footer">
                  <button className="btn-ghost" onClick={() => setShowNewProjectModal(false)}>Cancel</button>
                  <button className="btn-primary" onClick={createProject} disabled={busy}>
                    {busy ? "Creating…" : "Create Project"}
                  </button>
                </div>
              </div>
            </div>
          )}
        </div>
      </div>
    );
  }

  // The panels describe whatever composition is being edited, while export
  // always uses the main composition.
  const comp = activePrecomp
    ? {
        ...project.composition,
        name: activePrecomp.name,
        width: activePrecomp.width,
        height: activePrecomp.height,
        duration: activePrecomp.duration,
        backgroundColor:
          activePrecomp.backgroundColor ?? project.composition.backgroundColor,
      }
    : project.composition;
  const selectedColors = selectedLayer ? CLIP_COLORS[selectedLayer.layerType] : null;

  // Mirror the export handler's bitrate parsing so the estimate disappears for
  // empty or invalid input.
  const parsedExportBitrate = Number(exportBitrate);
  const exportBitrateMbps =
    exportBitrate.trim() !== "" && Number.isFinite(parsedExportBitrate)
      ? parsedExportBitrate
      : null;
  const exportAudioMbps = exportAudio ? 0.192 : 0;
  const estimatedExportMb =
    exportBitrateMbps !== null
      ? ((exportBitrateMbps + exportAudioMbps) * project.composition.duration) / 8
      : null;

  // ── Editor ─────────────────────────────────────────────────────────────────
  return (
    <div className="app dark">
      {dragActive && (
        <div className="drop-overlay">
          <div className="drop-hint">
            <span className="drop-icon" aria-hidden="true"><svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.5" strokeLinecap="round" strokeLinejoin="round"><path d="M12 3v12"/><path d="M7 11l5 5 5-5"/><path d="M5 19h14"/></svg></span>
            <strong>Drop to import</strong>
            <span>Video, image or audio</span>
          </div>
        </div>
      )}
      <header className="titlebar" data-tauri-drag-region>
        <div className="titlebar-left" data-tauri-drag-region>
          <button
            className="tb-btn tb-back"
            title={projectDrawerOpen ? "Hide project and layers" : "Show project and layers"}
            aria-label="Toggle project and layers panel"
            aria-pressed={projectDrawerOpen}
            onClick={() => setProjectDrawerOpen(open => !open)}
          >
            <IconBack />
          </button>
          <div className="tb-brand" data-tauri-drag-region>
            <span className="logo-mark" data-tauri-drag-region aria-hidden="true"><span className="logo-mark-bar" /></span>
            <span className="logo-name" data-tauri-drag-region>OpenFlow</span>
            <span className="tb-brand-sep" data-tauri-drag-region aria-hidden="true" />
            <span className="proj-name" data-tauri-drag-region title={projectFile ?? undefined}>
              {project.name}
            </span>
            {dirty && <span className="proj-dirty" data-tauri-drag-region title="Unsaved changes" aria-label="Unsaved changes" />}
          </div>
        </div>
        <div className="titlebar-center" data-tauri-drag-region>
          {status
            ? <span className="title-status status-flash" data-tauri-drag-region>{status}</span>
            : <span className="title-status" data-tauri-drag-region>
                <span className={`title-status-dot ${playing ? "playing" : ""}`} aria-hidden="true" />
                {playing ? "Playing" : "Paused"}  {frameToTimecode(currentFrame, fps)} / {frameToTimecode(durationFrames, fps)}
              </span>}
        </div>
        <div className="titlebar-controls">
          <button
            className={`tb-btn tb-layers ${projectDrawerOpen ? "active" : ""}`}
            title="Project and layers"
            aria-label="Project and layers panel"
            aria-pressed={projectDrawerOpen}
            onClick={() => setProjectDrawerOpen(open => !open)}
          >
            <IconLayers />
          </button>
          <div className="menu-wrap" ref={fileMenuRef}>
            <button
              className={`tb-btn tb-menu ${fileMenuOpen ? "open" : ""}`}
              title="File menu"
              aria-haspopup="menu"
              aria-expanded={fileMenuOpen}
              onClick={() => setFileMenuOpen(open => !open)}
            >
              File
            </button>
            {fileMenuOpen && (
            <div className="file-menu" role="menu">
              <button
                className="file-menu-item"
                role="menuitem"
                onClick={() => {
                  setFileMenuOpen(false);
                  requestNewProject();
                }}
              >
                New project
              </button>
              <button
                className="file-menu-item"
                role="menuitem"
                onClick={() => {
                  setFileMenuOpen(false);
                  void openProject();
                }}
              >
                Open project
              </button>
              <button
                className="file-menu-item"
                role="menuitem"
                disabled={!project}
                onClick={() => {
                  setFileMenuOpen(false);
                  void saveProject();
                }}
              >
                Save
              </button>
              <button
                className="file-menu-item"
                role="menuitem"
                disabled={!project}
                onClick={() => {
                  setFileMenuOpen(false);
                  void saveProjectAs();
                }}
              >
                Save as
              </button>
              <div className="file-menu-sep" />
              <button
                className="file-menu-item"
                role="menuitem"
                disabled={!project || activeCompId !== null}
                title={
                  activeCompId !== null
                    ? "Return to the main composition to edit project settings"
                    : undefined
                }
                onClick={() => {
                  setFileMenuOpen(false);
                  openProjectSettings();
                }}
              >
                Project settings
              </button>
              <button
                className="file-menu-item"
                role="menuitem"
                onClick={() => {
                  setFileMenuOpen(false);
                  openAppSettings();
                }}
              >
                Settings
              </button>
              <div className="file-menu-sep" />
              <button
                className="file-menu-item"
                role="menuitem"
                disabled={!project}
                onClick={() => {
                  setFileMenuOpen(false);
                  void closeProject();
                }}
              >
                Close Project
              </button>
              <div className="file-menu-sep" />
              <div className="file-menu-label">Recent projects</div>
              {recentProjects.length === 0 ? (
                <div className="file-menu-empty">No recent projects</div>
              ) : (
                recentProjects.slice(0, 5).map(entry => (
                  <button
                    key={entry.path}
                    className="file-menu-item recent"
                    role="menuitem"
                    title={entry.path}
                    onClick={() => {
                      setFileMenuOpen(false);
                      void openRecent(entry);
                    }}
                  >
                    {entry.name}
                  </button>
                ))
              )}
            </div>
          )}
          </div>
          <span className="tb-sep" />
          <button className="tb-btn" title="Undo (Ctrl+Z)" aria-label="Undo" onClick={() => { void applyHistory("undo"); }}><IconUndo /></button>
          <button className="tb-btn" title="Redo (Ctrl+Shift+Z / Ctrl+Y)" aria-label="Redo" onClick={() => { void applyHistory("redo"); }}><IconRedo /></button>
          <span className="tb-sep" />
          <button className="tb-btn" title="Save (Ctrl+S)" aria-label="Save project" onClick={saveProject}><IconSave /></button>
          <button className="tb-btn" title="Open project (Ctrl+O)" aria-label="Open project" onClick={() => { void openProject(); }}><IconOpen /></button>
          <button className="tb-btn" title="Settings (theme & export defaults)" aria-label="Settings" onClick={openAppSettings}><IconGear /></button>
          <button
            className="tb-export"
            title="Export video"
            disabled={exportRunning}
            onClick={openExport}
          >
            <IconExport />
            <span>Export</span>
          </button>
          <span className="tb-sep" />
          <button
            className="tb-btn tb-window-btn"
            title="Minimize"
            aria-label="Minimize window"
            onClick={() => { void getCurrentWindow().minimize().catch(() => {}); }}
          ><svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8"><path d="M5 12h14"/></svg></button>
          <button
            className="tb-btn tb-window-btn"
            title="Maximize / Restore"
            aria-label="Maximize or restore window"
            onClick={() => { void getCurrentWindow().toggleMaximize().catch(() => {}); }}
          ><svg width="11" height="11" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8"><rect x="5" y="5" width="14" height="14" rx="1.5"/></svg></button>
          <button
            className="tb-btn tb-window-btn tb-close"
            title="Close window"
            aria-label="Close window"
            onClick={() => { void getCurrentWindow().close().catch(() => {}); }}
          ><svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round"><path d="M6 6l12 12M18 6 6 18"/></svg></button>
        </div>
      </header>

      <div className="workspace">
        {/* ═══ LEFT: Project & layers drawer ═══ */}
        {projectDrawerOpen && (
          <div
            className="drawer-backdrop"
            onClick={() => setProjectDrawerOpen(false)}
            aria-hidden="true"
          />
        )}
        <aside className={`panel panel-project ${projectDrawerOpen ? "open" : ""}`}>
          <div className="panel-header">
            <span>Project</span>
            <div className="panel-actions">
              <button className="panel-btn" title="Import media" onClick={() => { void importMedia(); }}>+</button>
              <button
                className="panel-btn drawer-close"
                title="Close panel"
                aria-label="Close project panel"
                onClick={() => setProjectDrawerOpen(false)}
              >✕</button>
            </div>
          </div>
          <div className="search-bar">
            <IconSearch />
            <input
              placeholder="Filter layers…"
              value={projectFilter}
              onChange={e => setProjectFilter(e.target.value)}
            />
          </div>

          <div className="project-tree">
            <div className="tree-folder">
              <div className="folder-row static">
                <span className="chevron">▾</span>
                <span className="folder-icon"><IconGrid /></span>
                <span>{comp.name}</span>
                <span className="tree-count">{layers.length}</span>
              </div>
              {projectLayers.map(layer => (
                <button
                  key={layer.id}
                  className={`tree-item tree-layer ${selectedIdSet.has(layer.id) ? "selected" : ""} ${missingIds.has(layer.id) ? "missing-media" : ""}`}
                  onClick={e => selectLayer(layer.id, e, projectIds)}
                  onDoubleClick={() => {
                    if (layer.layerType === "Precomp" && layer.precompId) {
                      enterPrecomp(layer.precompId);
                    }
                  }}
                  title={missingIds.has(layer.id) ? `Missing: ${missingMediaById.get(layer.id)?.path ?? ""}` : "Double-click a pre-comp layer to edit it"}
                >
                  <span
                    className="layer-type-dot"
                    style={{ background: CLIP_COLORS[layer.layerType]?.border ?? "#555" }}
                  />
                  <span className="tree-layer-name">{layer.name}</span>
                  {missingIds.has(layer.id) && <span className="missing-badge">⚠</span>}
                  <span className="file-ext">{layer.layerType.toUpperCase()}</span>
                </button>
              ))}
            </div>
          </div>

          <div className="panel-divider" />
          <div className="panel-header">
            <span>Composition</span>
            <button
              className="panel-btn"
              title={
                activeCompId !== null
                  ? "Return to the main composition to edit project settings"
                  : "Project settings"
              }
              disabled={activeCompId !== null}
              onClick={openProjectSettings}
            >
              ⚙
            </button>
          </div>
          <div className="comp-info">
            <div className="comp-row"><span>Resolution</span><span>{comp.width} × {comp.height}</span></div>
            <div className="comp-row"><span>Frame Rate</span><span>{fps} fps</span></div>
            <div className="comp-row"><span>Duration</span><span>{round(duration, 2)} s</span></div>
            <div className="comp-row"><span>Layers</span><span>{layers.length}</span></div>
            <div className="comp-row">
              <span>Effects</span>
              <span>
                {project.effects.length + layers.reduce((sum, layer) => sum + (layer.effects?.length ?? 0), 0)}
              </span>
            </div>
          </div>

          {(project.precomps?.length ?? 0) > 0 && (
            <>
              <div className="panel-divider" />
              <div className="panel-header"><span>Pre-comps</span></div>
              <div className="comp-info precomp-list">
                {(project.precomps ?? []).map(precomp => (
                  <button
                    key={precomp.id}
                    className={`tree-item tree-layer ${activeCompId === precomp.id ? "selected" : ""}`}
                    title={`Edit ${precomp.name}`}
                    onClick={() => enterPrecomp(precomp.id)}
                  >
                    <span
                      className="layer-type-dot"
                      style={{ background: CLIP_COLORS.Precomp.border }}
                    />
                    <span className="tree-layer-name">{precomp.name}</span>
                    <span className="file-ext">{precomp.layers.length} layers</span>
                  </button>
                ))}
              </div>
            </>
          )}
        </aside>

        {/* ═══ CENTER TOP: Viewer ═══ */}
        <section className="viewer-area">
          <div className="viewer-toolbar">
            <div className="tools-group">
              {toolBtn("selection", "Selection (V)", <IconSelection />)}
              {toolBtn("hand", "Pan (H)", <IconHand />)}
              {toolBtn("zoom", "Zoom (Z)", <IconZoom />)}
            </div>
            <div className="tools-group tools-group-right">
              <button
                className={`tool-btn grid-btn ${showGrid ? "active" : ""}`}
                title={showGrid ? "Hide composition grid" : "Show composition grid"}
                aria-label="Toggle composition grid"
                aria-pressed={showGrid}
                onClick={() => setShowGrid(g => !g)}
              >
                <IconGrid />
              </button>
              <span className="viewer-meta">{comp.name}</span>
              <button
                className={`tool-btn draft-btn ${draftPreview ? "active" : ""}`}
                title="Render preview at half resolution for smoother playback"
                aria-label="Draft preview quality (half resolution)"
                aria-pressed={draftPreview}
                onClick={toggleDraftPreview}
              >
                Draft
              </button>
              <select className="view-select" defaultValue="Fit">
                <option>Fit</option>
                <option>50%</option>
                <option>100%</option>
              </select>
            </div>
          </div>

          {missingMedia.length > 0 && (
            <div className="media-warning">
              <span className="media-warning-icon">⚠</span>
              <span className="media-warning-text">
                {missingMedia.length} media file{missingMedia.length === 1 ? "" : "s"} missing
                {missingMedia.length === 1 ? ` — ${missingMedia[0].name}` : ""}
              </span>
              <button
                className="media-warning-btn"
                title={`Relink ${missingMedia[0].path}`}
                onClick={() => { void relinkMissing(missingMedia[0]); }}
              >
                Relink…
              </button>
              <button
                className="media-warning-btn"
                title="Search a folder for the missing files"
                onClick={() => { void searchMissingFolder(); }}
              >
                Search folder…
              </button>
            </div>
          )}

          <div className="canvas-area">
            <div className="preview-stage">
              <div
                className="preview-frame"
                style={{ aspectRatio: `${comp.width} / ${comp.height}` }}
              >
                {imageSrc ? (
                  <img src={imageSrc} alt="Preview" className="preview-img" />
                ) : (
                  <div className="preview-placeholder">
                    <span>Rendering…</span>
                  </div>
                )}
                {showGrid && imageSrc && (
                  <div className="preview-grid" aria-hidden="true">
                    <span className="pg-v" /><span className="pg-v" />
                    <span className="pg-h" /><span className="pg-h" />
                  </div>
                )}
              </div>
            </div>
            <div className="hud-overlay">
              <span className="hud-label">RGBA · Rust Compositor</span>
              <span className="hud-res">{comp.width}×{comp.height}</span>
              <span className="hud-fps">{fps} fps</span>
            </div>
          </div>

          <div className="transport-bar">
            <div className="tc-display">
              <span className="tc-main">{frameToTimecode(currentFrame, fps)}</span>
              <span className="tc-info">frame {currentFrame} / {durationFrames}</span>
            </div>
            <div className="transport-buttons">
              <button className="trans-btn" title="Go to start" onClick={() => seekToFrame(0)}><IconStart /></button>
              <button className="trans-btn" title="Previous frame (←)" onClick={() => stepFrame(-1)}><IconFrame /></button>
              <button
                className="trans-btn trans-play"
                title={playing ? "Pause (Space)" : "Play (Space)"}
                onClick={togglePlay}
              >
                {playing ? <IconPause /> : <IconPlay />}
              </button>
              <button className="trans-btn" title="Next frame (→)" onClick={() => stepFrame(1)}><IconFrame /></button>
              <button className="trans-btn" title="Go to end" onClick={() => seekToFrame(durationFrames)}><IconStart /></button>
              <button
                className={`trans-btn loop-btn${loopActive ? " on" : ""}`}
                title={loopActive
                  ? "Looping the In/Out range — click to stop (L)"
                  : "Loop the In/Out range (L)"}
                onClick={() => setLoopEnabled(value => !value)}
              >
                <IconLoop />
              </button>
            </div>
            <div className="transport-extra">
              <div className="level-meter" title="Output level (L/R)">
                {[audioLevel[0], audioLevel[1]].map((level, channel) => (
                  <span className="level-bar" key={channel}>
                    <i style={{ height: `${Math.min(100, Math.round(level * 100))}%` }} />
                  </span>
                ))}
              </div>
              <label className="master-volume" title="Master volume">
                <IconAudio />
                <input
                  type="range"
                  min={0}
                  max={2}
                  step={0.01}
                  value={masterVolume}
                  onChange={e => applyMasterVolume(Number(e.target.value))}
                />
                <span>{Math.round(masterVolume * 100)}%</span>
              </label>
              <span className="zoom-mini">{round((currentFrame / durationFrames) * 100, 0)}%</span>
            </div>
          </div>
        </section>

        {/* ═══ CENTER BOTTOM: Timeline ═══ */}
        <section className="timeline-area">
          <div className="timeline-toolbar">
            {activePrecomp && (
              <>
                <button
                  className="tl-tool precomp-back"
                  title="Back to the parent composition"
                  onClick={exitPrecomp}
                >
                  ← Back
                </button>
                <span className="precomp-crumb" title="Editing a pre-composition">
                  {activePrecomp.name}
                </span>
              </>
            )}
            <button className="tl-tool active">Layers</button>
            <button className="tl-tool" disabled>Graph Editor</button>
            <button
              className={`tl-tool snap-toggle ${snapEnabled ? "active" : ""}`}
              title={snapEnabled ? "Snapping on — click to disable" : "Snapping off — click to enable"}
              onClick={toggleSnap}
            >
              <IconMagnet />
              Snap
            </button>
            <button
              className="tl-tool"
              title="Add a marker at the playhead (M)"
              disabled={!!activePrecomp}
              onClick={() => { void addMarker(); }}
            >
              + Marker
            </button>
            <div className="tl-spacer" />
            <button
              className="tl-tool"
              title="Zoom out (-)"
              disabled={zoom <= MIN_ZOOM}
              onClick={() => zoomAroundPlayhead(zoom / 1.5)}
            >
              −
            </button>
            <button
              className="tl-tool"
              title="Zoom in (+)"
              disabled={zoom >= MAX_ZOOM}
              onClick={() => zoomAroundPlayhead(zoom * 1.5)}
            >
              +
            </button>
            <button
              className="tl-tool"
              title="Fit the whole composition (0)"
              disabled={zoom === MIN_ZOOM && clampedScrollTime === 0}
              onClick={fitTimeline}
            >
              Fit
            </button>
            <div className="add-layer-wrap">
              <button
                className="tl-tool primary"
                onClick={() => setAddMenuOpen(o => !o)}
              >
                + Add Layer
              </button>
              {addMenuOpen && (
                <div className="add-layer-menu">
                  <button className="add-layer-item" onClick={() => { void importMedia(); }}>
                    <span className="layer-type-dot type-image" />
                    Import Media…
                  </button>
                  <button className="add-layer-item" onClick={() => { void importSubtitles(); }}>
                    <span className="layer-type-dot type-text" />
                    Import Subtitles…
                  </button>
                  <button className="add-layer-item" onClick={() => { void createPrecompLayer(); }}>
                    <span className="layer-type-dot type-precomp" />
                    New Pre-comp
                  </button>
                  <div className="add-layer-sep" />
                  {LAYER_TYPES.map(t => (
                    <button key={t.value} className="add-layer-item" onClick={() => addLayer(t.value)}>
                      <span className={`layer-type-dot type-${t.value}`} />
                      {t.label}
                    </button>
                  ))}
                </div>
              )}
            </div>
            <button
              className="tl-tool danger"
              title={allSelectedLocked ? "Selected layers are locked" : "Ripple delete selected layers (Shift+Delete)"}
              disabled={selectedLayerIds.length === 0 || allSelectedLocked}
              onClick={() => { void rippleDeleteSelectedLayers(); }}
            >
              Ripple Delete
            </button>
            <button
              className="tl-tool danger"
              title={allSelectedLocked ? "Selected layers are locked" : "Delete selected layers (Delete)"}
              disabled={selectedLayerIds.length === 0 || allSelectedLocked}
              onClick={() => { void deleteSelectedLayers(); }}
            >
              Delete
            </button>
            <button
              className="tl-tool"
              title="Group selected layers (Ctrl+G)"
              disabled={selectedLayerIds.length === 0}
              onClick={() => { void groupSelectedLayers(); }}
            >
              Group
            </button>
            <button
              className="tl-tool"
              title="Ungroup selected layers (Ctrl+Shift+G)"
              disabled={selectedLayerIds.length === 0}
              onClick={() => { void ungroupSelectedLayers(); }}
            >
              Ungroup
            </button>
            <button
              className="tl-tool"
              title="Split selected clips (or the clip under the playhead) at the playhead (S)"
              onClick={() => { void splitSelectedLayers(); }}
            >
              Split
            </button>
            <button
              className={`tl-tool ${selectionHasLink ? "on" : ""}`}
              title={
                selectionHasLink
                  ? "Unlink selected layers"
                  : "Link selected layers so they move, trim and split together"
              }
              disabled={selectedLayerIds.length === 0}
              onClick={toggleSelectedLink}
            >
              {selectionHasLink ? "Unlink" : "Link"}
            </button>
            {selectedLayer?.layerType === "Precomp" && (
              <>
                <button
                  className="tl-tool"
                  title="Edit this pre-comp's contents"
                  onClick={enterSelectedPrecomp}
                >
                  Open Pre-comp
                </button>
                <button
                  className="tl-tool"
                  title="Merge the pre-comp layers into this composition"
                  onClick={() => { void explodeSelectedPrecomp(); }}
                >
                  Explode
                </button>
              </>
            )}
          </div>

          {!activePrecomp && markers.length > 0 && (
            <div className="marker-strip">
              {markers.map(marker => (
                <div key={marker.id} className="marker-chip">
                  {editingMarkerId === marker.id ? (
                    <input
                      className="marker-edit"
                      autoFocus
                      maxLength={120}
                      value={markerNameDraft}
                      onChange={e => setMarkerNameDraft(e.target.value)}
                      onBlur={commitMarkerRename}
                      onKeyDown={e => {
                        if (e.key === "Enter") {
                          e.preventDefault();
                          e.currentTarget.blur();
                        } else if (e.key === "Escape") {
                          e.preventDefault();
                          markerEditCancelRef.current = true;
                          setEditingMarkerId(null);
                          setMarkerNameDraft("");
                        }
                      }}
                    />
                  ) : (
                    <button
                      className="marker-chip-main"
                      title={`${marker.name || formatRulerLabel(marker.time)} — click to seek, double-click to rename`}
                      onClick={() => seekToMarker(marker)}
                      onDoubleClick={() => startMarkerRename(marker)}
                    >
                      <span className="marker-dot" />
                      <span className="marker-chip-label">
                        {marker.name || formatRulerLabel(marker.time)}
                      </span>
                    </button>
                  )}
                  <button
                    className="marker-remove"
                    title="Remove marker"
                    onClick={() => { void removeMarker(marker.id); }}
                  >×</button>
                </div>
              ))}
            </div>
          )}

          <div className="timeline-body" ref={timelineBodyRef}>
            <div
              className="timeline-ruler"
              onPointerDown={onRulerPointerDown}
              onPointerMove={onRulerPointerMove}
              onPointerUp={onRulerPointerUp}
            >
              {rulerMinors.map(s => (
                <span key={s} className="ruler-tick" style={{ left: TRACK_GUTTER_PX + timeToPx(s) }} />
              ))}
              {rulerMarks.map(s => (
                <span key={s} className="ruler-mark" style={{ left: TRACK_GUTTER_PX + timeToPx(s) }}>
                  {formatRulerLabel(s)}
                </span>
              ))}
              {(rangeStart !== null || rangeEnd !== null) && (
                <div
                  className="range-shade"
                  title="Export in/out range"
                  style={{
                    left: TRACK_GUTTER_PX + timeToPx(rangeStart ?? 0),
                    width: Math.max(
                      0,
                      timeToPx(rangeEnd ?? duration) - timeToPx(rangeStart ?? 0),
                    ),
                  }}
                />
              )}
              {!activePrecomp && markers.map(marker => (
                <button
                  key={marker.id}
                  className="ruler-marker"
                  style={{ left: TRACK_GUTTER_PX + timeToPx(marker.time) }}
                  title={`${marker.name || formatRulerLabel(marker.time)} — drag to move, click to seek`}
                  onPointerDown={e => beginMarkerDrag(marker, e)}
                  onPointerMove={moveMarkerDrag}
                  onPointerUp={e => { void endMarkerDrag(e); }}
                  onPointerCancel={e => { void endMarkerDrag(e); }}
                  onClick={e => {
                    e.stopPropagation();
                    seekToMarker(marker);
                  }}
                >
                  <span className="ruler-marker-flag" />
                </button>
              ))}
              <div
                className="playhead"
                style={{ left: TRACK_GUTTER_PX + timeToPx(currentFrame / fps) }}
              >
                <span
                  className="playhead-pill"
                  style={{
                    left: Math.max(0, 24 - (TRACK_GUTTER_PX + timeToPx(currentFrame / fps))),
                    transform: `translateX(${TRACK_GUTTER_PX + timeToPx(currentFrame / fps) < 24 ? "0" : "-50%"})`,
                  }}
                >{formatRulerLabel(currentFrame / fps)}</span>
              </div>
            </div>

            {/* Full-height playhead line through the tracks (the ruler keeps
                the timecode pill). Anchored to the timeline body so it spans
                the ruler-to-scrollbar height like AbsentMotion's. */}
            <div
              className="playhead-line"
              style={{ left: TRACK_GUTTER_PX + timeToPx(currentFrame / fps) }}
            />

            {snapGuide !== null && (
              <div
                className="snap-guide"
                style={{ left: TRACK_GUTTER_PX + timeToPx(snapGuide) }}
              />
            )}

            <div
              className="layer-tracks"
              ref={timelineViewportRef}
              onClick={e => {
                const target = e.target;
                if (target instanceof HTMLElement && !target.closest(".layer-track")) {
                  clearLayerSelection();
                }
              }}
            >
              {layers.length === 0 && (
                <div className="empty-timeline">
                  No layers yet — use <strong>+ Add Layer</strong> to start building the composition.
                </div>
              )}
              {layerOrder.map(layer => {
                const colors = CLIP_COLORS[layer.layerType] ?? CLIP_COLORS.Null;
                const kfs = keyframeTimes(layer);
                const peaks = waveforms[waveformKey(layer)];
                return (
                  <div
                    key={layer.id}
                    className={`layer-track ${selectedIdSet.has(layer.id) ? "selected" : ""} ${!layer.visible ? "hidden-layer" : ""} ${missingIds.has(layer.id) ? "missing-media" : ""}`}
                    onClick={e => selectLayer(layer.id, e, timelineIds)}
                  >
                    <div className="track-header">
                      <div className="track-icons">
                      <button
                        className={`track-icon-btn ${layer.visible ? "on" : "off"}`}
                        title={layer.visible ? "Hide layer" : "Show layer"}
                        onClick={e => { e.stopPropagation(); toggleLayerFlag(layer, "visible"); }}
                      >
                        <IconEye />
                      </button>
                      <button
                        className={`track-icon-btn ${layer.locked ? "on" : "off"}`}
                        title={layer.locked ? "Unlock layer" : "Lock layer"}
                        onClick={e => { e.stopPropagation(); toggleLayerFlag(layer, "locked"); }}
                      >
                        <IconLock />
                      </button>
                      {layer.layerType === "Video" || layer.layerType === "Audio" ? (
                        <button
                          className={`track-icon-btn ${layer.solo ? "solo-on" : "off"}`}
                          title={layer.solo ? "Un-solo layer" : "Solo layer"}
                          onClick={e => {
                            e.stopPropagation();
                            updateLayerField(layer, { solo: !layer.solo });
                          }}
                        >
                          <IconSolo />
                        </button>
                      ) : (
                        <span className="track-icon-btn dim"><IconSolo /></span>
                      )}
                      {layer.layerType === "Video" || layer.layerType === "Audio" ? (
                        <button
                          className={`track-icon-btn ${layer.muted ? "off" : "on"}`}
                          title={layer.muted ? "Unmute layer" : "Mute layer"}
                          onClick={e => {
                            e.stopPropagation();
                            const muted = !layer.muted;
                            updateLayerField(layer, { muted });
                            sendAudioGains({ id: layer.id, muted });
                          }}
                        >
                          <IconAudio />
                        </button>
                      ) : (
                        <span className="track-icon-btn dim"><IconAudio /></span>
                      )}
                      </div>
                      <div className="track-meta">
                      <span
                        className="track-label"
                        title={layer.layerType === "Precomp" ? "Double-click to edit this pre-comp" : undefined}
                        onDoubleClick={() => {
                          if (layer.layerType === "Precomp" && layer.precompId) {
                            enterPrecomp(layer.precompId);
                          }
                        }}
                      >
                        {layer.name}
                      </span>
                      {missingIds.has(layer.id) && (
                        <span
                          className="missing-badge"
                          title={`Media missing: ${missingMediaById.get(layer.id)?.path ?? ""}`}
                        >
                          ⚠
                        </span>
                      )}
                      <span className="track-type-tag">{layer.layerType}</span>
                      </div>
                    </div>
                    <div className="track-body">
                      <div
                        className={`clip-bar clip-type-${layer.layerType.toLowerCase()} ${layer.blendMode !== "Normal" ? "blend-special" : ""}`}
                        title={layer.locked ? "Locked — unlock to move" : "Drag to move"}
                        style={{ left: timeToPx(layer.startTime), width: Math.max(0, layer.duration * pixelsPerSecond), background: layer.labelColor ?? undefined, borderColor: layer.labelColor ?? colors.border, cursor: layer.locked ? "not-allowed" : undefined }}
                        onPointerDown={e => beginLayerDrag(layer, e, timelineIds)}
                        onPointerMove={moveLayerDrag}
                        onPointerUp={e => { void endLayerDrag(e); }}
                        onPointerCancel={cancelLayerDrag}
                        onClick={e => e.stopPropagation()}
                      >
                        {layer.labelColor && (
                          <span className="clip-label-color" style={{ background: layer.labelColor }} />
                        )}
                        {peaks && peaks.length > 0 && (
                          <svg
                            className="clip-waveform"
                            viewBox="0 0 100 100"
                            preserveAspectRatio="none"
                            aria-hidden="true"
                          >
                            <path d={waveformPath(peaks)} fill={colors.text} />
                          </svg>
                        )}
                        {transitionIn && (
                          <span
                            className="clip-transition in"
                            style={{ width: `${Math.min(100, (transitionIn.duration / Math.max(0.01, layer.duration)) * 100)}%` }}
                          />
                        )}
                        {transitionOut && (
                          <span
                            className="clip-transition out"
                            style={{ width: `${Math.min(100, (transitionOut.duration / Math.max(0.01, layer.duration)) * 100)}%` }}
                          />
                        )}
                        <span className="clip-label" style={{ color: colors.text }}>
                          {layer.blendMode !== "Normal" ? `${layer.blendMode} · ` : ""}{layer.name}
                        </span>
                        {layer.groupId && (
                          <span className="clip-group-badge" title="Grouped layer">Group</span>
                        )}
                        {layer.linkGroup && (
                          <span className="clip-group-badge" title="Linked A/V layer — moves, trims and splits with its partner">Link</span>
                        )}
                        {!layer.locked && (
                          <>
                            <span
                              className="clip-trim-handle start"
                              title="Trim layer start (Alt: ripple, Shift+Alt: roll)"
                              onPointerDown={e => beginTrimDrag(layer, "start", e)}
                              onPointerMove={moveTrimDrag}
                              onPointerUp={e => { void endTrimDrag(e); }}
                              onPointerCancel={cancelTrimDrag}
                            />
                            <span
                              className="clip-trim-handle end"
                              title="Trim layer end (Alt: ripple, Shift+Alt: roll)"
                              onPointerDown={e => beginTrimDrag(layer, "end", e)}
                              onPointerMove={moveTrimDrag}
                              onPointerUp={e => { void endTrimDrag(e); }}
                              onPointerCancel={cancelTrimDrag}
                            />
                          </>
                        )}
                      </div>
                      {kfs.map(t => {
                        const dragging = kfDrag !== null
                          && kfDrag.layerId === layer.id
                          && Math.abs(kfDrag.from - t) < 1e-4;
                        const at = layer.startTime + (dragging ? kfDrag.to : t);
                        return (
                          <span
                            key={t}
                            className={`kf-marker${dragging ? " dragging" : ""}`}
                            // Stored times are layer-local; draw them on the
                            // timeline at the clip's in point.
                            style={{ left: timeToPx(at) }}
                            title={layer.locked
                              ? "Layer is locked"
                              : `Keyframe @ ${round(at, 2)}s — drag to move, double-click to remove`}
                            onPointerDown={e => beginKeyframeDrag(e, layer, t)}
                            onDoubleClick={e => { e.stopPropagation(); void removeKeyframesAt(layer, t); }}
                          >
                            ◆
                          </span>
                        );
                      })}
                    </div>
                  </div>
                );
              })}
            </div>

            {maxScrollTime > 0 && (
              <div className="timeline-hscroll">
                <input
                  type="range"
                  min={0}
                  max={maxScrollTime}
                  step={Math.max(0.001, maxScrollTime / 1000)}
                  value={clampedScrollTime}
                  onChange={e => setScrollTime(Number(e.target.value))}
                  title="Timeline horizontal scroll"
                />
              </div>
            )}
          </div>
        </section>

        {/* ═══ RIGHT: Inspector (properties + effects) ═══ */}
        <aside className="panel-right">
          <div className="inspector-rail" role="tablist" aria-label="Inspector sections">
            <button
              role="tab"
              aria-selected={inspectorTab === "props"}
              className={`rail-tab ${inspectorTab === "props" ? "active" : ""}`}
              title="Properties"
              onClick={() => setInspectorTab("props")}
            >
              <IconSliders />
              <span>Props</span>
            </button>
            <button
              role="tab"
              aria-selected={inspectorTab === "effects"}
              className={`rail-tab ${inspectorTab === "effects" ? "active" : ""}`}
              title="Effects & presets"
              onClick={() => setInspectorTab("effects")}
            >
              <IconSpark />
              <span>Effects</span>
            </button>
          </div>
          <div className="inspector-body">
          {inspectorTab === "props" && (
          <div className="prop-panel">
            <div className="panel-header">
              <span>Inspector</span>
              <div className="panel-actions">
                {selectedLayer && (
                  <span className="selected-chip" style={{ borderColor: selectedColors?.border }}>
                    {selectedLayer.name}
                    {selectedLayerIds.length > 1 ? ` +${selectedLayerIds.length - 1}` : ""}
                  </span>
                )}
              </div>
            </div>
            {selectedLayer ? (
              <div className="props-content">
                <div className="prop-section">
                  <div className="prop-section-title">Transform</div>
                  <PropertyRow
                    label="Position"
                    value={transform ? `${round(transform.x)}, ${round(transform.y)}` : "—"}
                    onKeyframe={() => addKeyframe("position")}
                    hasKeyframes={selectedLayer.animation.position.length > 0}
                    disabled={selectedLayer.locked}
                  />
                  <KeyframeEditor
                    key={`${selectedLayer.id}-position`}
                    property="position"
                    keyframes={selectedLayer.animation.position}
                    onUpdate={(time, patch) => updateKeyframe(selectedLayer, "position", time, patch)}
                    onRemove={time => removeKeyframe(selectedLayer, "position", time)}
                    disabled={selectedLayer.locked}
                  />
                  <PropertyRow
                    label="Scale"
                    value={transform ? `${round(transform.scaleX)}%, ${round(transform.scaleY)}%` : "—"}
                    onKeyframe={() => addKeyframe("scale")}
                    hasKeyframes={selectedLayer.animation.scale.length > 0}
                    disabled={selectedLayer.locked}
                  />
                  <KeyframeEditor
                    key={`${selectedLayer.id}-scale`}
                    property="scale"
                    keyframes={selectedLayer.animation.scale}
                    onUpdate={(time, patch) => updateKeyframe(selectedLayer, "scale", time, patch)}
                    onRemove={time => removeKeyframe(selectedLayer, "scale", time)}
                    disabled={selectedLayer.locked}
                  />
                  <PropertyRow
                    label="Rotation"
                    value={transform ? `${round(transform.rotation)}°` : "—"}
                    onKeyframe={() => addKeyframe("rotation")}
                    hasKeyframes={selectedLayer.animation.rotation.length > 0}
                    disabled={selectedLayer.locked}
                  />
                  <KeyframeEditor
                    key={`${selectedLayer.id}-rotation`}
                    property="rotation"
                    keyframes={selectedLayer.animation.rotation}
                    onUpdate={(time, patch) => updateKeyframe(selectedLayer, "rotation", time, patch)}
                    onRemove={time => removeKeyframe(selectedLayer, "rotation", time)}
                    disabled={selectedLayer.locked}
                  />
                  <PropertyRow
                    label="Opacity"
                    value={transform ? `${round(transform.opacity)}%` : "—"}
                    onKeyframe={() => addKeyframe("opacity")}
                    hasKeyframes={selectedLayer.animation.opacity.length > 0}
                    disabled={selectedLayer.locked}
                  />
                  <KeyframeEditor
                    key={`${selectedLayer.id}-opacity`}
                    property="opacity"
                    keyframes={selectedLayer.animation.opacity}
                    onUpdate={(time, patch) => updateKeyframe(selectedLayer, "opacity", time, patch)}
                    onRemove={time => removeKeyframe(selectedLayer, "opacity", time)}
                    disabled={selectedLayer.locked}
                  />
                </div>

                {selectedLayer.layerType === "Text" && (
                  <div className="prop-section">
                    <div className="prop-section-title">Text</div>
                    <div className="prop-field">
                      <label className="prop-label">Content</label>
                      <textarea
                        className="text-content-input"
                        rows={2}
                        value={selectedLayer.textContent ?? ""}
                        placeholder="Type text…"
                        disabled={selectedLayer.locked}
                        onChange={e => updateLayerField(selectedLayer, { textContent: e.target.value }, true)}
                      />
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Font</span>
                      <select
                        className="prop-select"
                        value={selectedLayer.fontFamily ?? DEFAULT_FONT_FAMILY}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Font family"}
                        onChange={e => updateLayerField(selectedLayer, { fontFamily: e.target.value })}
                      >
                        {FONT_FAMILIES.map(family => (
                          <option key={family} value={family}>{family}</option>
                        ))}
                      </select>
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Size</span>
                      <input
                        type="number"
                        className="prop-number-input"
                        min={4}
                        max={2000}
                        value={selectedLayer.fontSize ?? 72}
                        disabled={selectedLayer.locked}
                        onChange={e =>
                          updateLayerField(selectedLayer, {
                            fontSize: parseFloat(e.target.value) || 72,
                          }, true)
                        }
                      />
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Style</span>
                      <div className="text-btn-group">
                        <button
                          type="button"
                          className={`prop-toggle text-style-btn text-bold ${selectedLayer.bold ? "on" : ""}`}
                          disabled={selectedLayer.locked}
                          title={selectedLayer.locked ? "Layer is locked" : "Bold"}
                          onClick={() => updateLayerField(selectedLayer, { bold: !selectedLayer.bold })}
                        >
                          B
                        </button>
                        <button
                          type="button"
                          className={`prop-toggle text-style-btn text-italic ${selectedLayer.italic ? "on" : ""}`}
                          disabled={selectedLayer.locked}
                          title={selectedLayer.locked ? "Layer is locked" : "Italic"}
                          onClick={() => updateLayerField(selectedLayer, { italic: !selectedLayer.italic })}
                        >
                          I
                        </button>
                      </div>
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Align</span>
                      <div className="text-btn-group">
                        {TEXT_ALIGNS.map(align => (
                          <button
                            key={align.value}
                            type="button"
                            className={`prop-toggle text-style-btn ${normalizeTextAlign(selectedLayer.textAlign) === align.value ? "on" : ""}`}
                            disabled={selectedLayer.locked}
                            title={selectedLayer.locked ? "Layer is locked" : `Align ${align.label.toLowerCase()}`}
                            onClick={() => updateLayerField(selectedLayer, { textAlign: align.value })}
                          >
                            {align.label}
                          </button>
                        ))}
                      </div>
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Line Height</span>
                      <input
                        type="number"
                        className="prop-number-input"
                        min={0.5}
                        max={4}
                        step={0.05}
                        value={selectedLayer.lineHeight ?? DEFAULT_LINE_HEIGHT}
                        disabled={selectedLayer.locked}
                        onChange={e =>
                          updateLayerField(selectedLayer, {
                            lineHeight: parseFloat(e.target.value) || DEFAULT_LINE_HEIGHT,
                          }, true)
                        }
                      />
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Tracking</span>
                      <input
                        type="number"
                        className="prop-number-input"
                        min={-50}
                        max={200}
                        step={0.5}
                        value={selectedLayer.letterSpacing ?? 0}
                        disabled={selectedLayer.locked}
                        title="Extra spacing between glyphs, in composition pixels"
                        onChange={e =>
                          updateLayerField(selectedLayer, {
                            letterSpacing: parseFloat(e.target.value) || 0,
                          }, true)
                        }
                      />
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Wrap</span>
                      <button
                        className={`prop-toggle ${selectedLayer.textWrap ? "on" : ""}`}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.textWrap ? "Wrap long lines to the box width" : "Let lines run past the box"}
                        onClick={() => updateLayerField(selectedLayer, { textWrap: !selectedLayer.textWrap })}
                      >
                        {selectedLayer.textWrap ? "On" : "Off"}
                      </button>
                    </div>
                    {selectedLayer.textWrap && (
                      <div className="prop-row">
                        <span className="prop-label">Wrap Width</span>
                        <input
                          type="number"
                          className="prop-number-input"
                          min={16}
                          max={4096}
                          step={10}
                          value={Math.round(selectedLayer.width)}
                          disabled={selectedLayer.locked}
                          title="Box width used for wrapping"
                          onChange={e =>
                            updateLayerField(selectedLayer, {
                              width: Math.max(16, parseFloat(e.target.value) || 16),
                            }, true)
                          }
                        />
                      </div>
                    )}
                    <div className="prop-row">
                      <span className="prop-label">Fill</span>
                      <input
                        type="color"
                        className="prop-color-input"
                        value={selectedLayer.color ?? "#ffffff"}
                        disabled={selectedLayer.locked}
                        onChange={e => updateLayerField(selectedLayer, { color: e.target.value })}
                      />
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Stroke</span>
                      <div className="text-btn-group">
                        <input
                          type="color"
                          className="prop-color-input"
                          value={selectedLayer.strokeColor ?? "#000000"}
                          disabled={selectedLayer.locked}
                          onChange={e => updateLayerField(selectedLayer, { strokeColor: e.target.value })}
                        />
                        <input
                          type="number"
                          className="prop-number-input text-narrow-input"
                          min={0}
                          max={40}
                          step={0.5}
                          value={selectedLayer.strokeWidth ?? 0}
                          disabled={selectedLayer.locked}
                          title="Stroke width"
                          onChange={e =>
                            updateLayerField(selectedLayer, {
                              strokeWidth: Math.max(0, parseFloat(e.target.value) || 0),
                            }, true)
                          }
                        />
                      </div>
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Shadow</span>
                      <div className="text-btn-group">
                        <input
                          type="color"
                          className="prop-color-input"
                          value={selectedLayer.shadowColor ?? "#000000"}
                          disabled={selectedLayer.locked}
                          onChange={e => updateLayerField(selectedLayer, { shadowColor: e.target.value })}
                        />
                        <input
                          type="number"
                          className="prop-number-input text-narrow-input"
                          min={0}
                          max={64}
                          step={0.5}
                          value={selectedLayer.shadowBlur ?? 0}
                          disabled={selectedLayer.locked}
                          title="Shadow blur"
                          onChange={e =>
                            updateLayerField(selectedLayer, {
                              shadowBlur: Math.max(0, parseFloat(e.target.value) || 0),
                            }, true)
                          }
                        />
                      </div>
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Shadow Offset</span>
                      <div className="text-btn-group">
                        <input
                          type="number"
                          className="prop-number-input text-narrow-input"
                          step={1}
                          value={selectedLayer.shadowOffset?.x ?? 0}
                          disabled={selectedLayer.locked}
                          title="Shadow offset X"
                          onChange={e =>
                            updateLayerField(selectedLayer, {
                              shadowOffset: {
                                x: parseFloat(e.target.value) || 0,
                                y: selectedLayer.shadowOffset?.y ?? 0,
                              },
                            }, true)
                          }
                        />
                        <input
                          type="number"
                          className="prop-number-input text-narrow-input"
                          step={1}
                          value={selectedLayer.shadowOffset?.y ?? 0}
                          disabled={selectedLayer.locked}
                          title="Shadow offset Y"
                          onChange={e =>
                            updateLayerField(selectedLayer, {
                              shadowOffset: {
                                x: selectedLayer.shadowOffset?.x ?? 0,
                                y: parseFloat(e.target.value) || 0,
                              },
                            }, true)
                          }
                        />
                      </div>
                    </div>
                  </div>
                )}

                {selectedLayer.layerType === "Text" && (
                  <div className="prop-section">
                    <div className="prop-section-title">Text Animation</div>
                    <div className="text-presets-grid">
                      {TEXT_ANIM_PRESETS.map(preset => (
                        <button
                          key={preset.id}
                          type="button"
                          className="text-preset-btn"
                          disabled={selectedLayer.locked}
                          title={selectedLayer.locked ? "Layer is locked" : preset.label}
                          onClick={async () => {
                            try {
                              const updated = await invoke<Layer>("apply_text_preset", {
                                layerId: selectedLayer.id,
                                preset: preset.id,
                              });
                              replaceLayer(updated);
                              flashStatus(`Applied ${preset.label}`);
                              invalidatePreview();
                            } catch (e) {
                              console.error(e);
                              flashStatus("Could not apply preset");
                            }
                          }}
                        >
                          {preset.label}
                        </button>
                      ))}
                    </div>
                  </div>
                )}

                {supportsMask(selectedLayer) && (
                  <div className="prop-section">
                    <div className="prop-section-title">Mask</div>
                    <div className="prop-row">
                      <span className="prop-label">Enable</span>
                      <button
                        type="button"
                        className={`prop-toggle ${activeMask.enabled ? "on" : ""}`}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Enable mask"}
                        onClick={() => updateSelectedMask({ enabled: !activeMask.enabled })}
                      >
                        {activeMask.enabled ? "On" : "Off"}
                      </button>
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Shape</span>
                      <select
                        className="prop-select"
                        value={activeMask.kind}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Mask shape"}
                        onChange={e => updateSelectedMask({ kind: e.target.value })}
                      >
                        {MASK_KINDS.map(kind => (
                          <option key={kind.value} value={kind.value}>{kind.label}</option>
                        ))}
                      </select>
                    </div>
                    {MASK_PERCENT_FIELDS.map(({ key, label }) => (
                      <div className="prop-slider-row mask-slider-row" key={key}>
                        <div className="mask-slider-head">
                          <span className="prop-label">{label}</span>
                          <span className="prop-value">{Math.round(activeMask[key] * 100)}%</span>
                        </div>
                        <input
                          type="range"
                          className="export-slider"
                          min={0}
                          max={100}
                          step={1}
                          value={Math.round(activeMask[key] * 100)}
                          disabled={selectedLayer.locked}
                          title={selectedLayer.locked ? "Layer is locked" : `Mask ${label.toLowerCase()}`}
                          onChange={e => setMaskPercent(key, Number(e.target.value))}
                        />
                      </div>
                    ))}
                    <div className="prop-row">
                      <span className="prop-label">Rotation</span>
                      <input
                        type="number"
                        className="prop-number-input"
                        min={-360}
                        max={360}
                        step={1}
                        value={activeMask.rotation}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Mask rotation in degrees"}
                        onChange={e => updateSelectedMask({ rotation: parseFloat(e.target.value) || 0 })}
                      />
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Feather</span>
                      <input
                        type="number"
                        className="prop-number-input"
                        min={0}
                        max={500}
                        step={1}
                        value={activeMask.feather}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Soft edge width in composition pixels"}
                        onChange={e =>
                          updateSelectedMask({ feather: Math.max(0, parseFloat(e.target.value) || 0) })
                        }
                      />
                    </div>
                    <div className="prop-slider-row mask-slider-row">
                      <div className="mask-slider-head">
                        <span className="prop-label">Opacity</span>
                        <span className="prop-value">{Math.round(activeMask.opacity * 100)}%</span>
                      </div>
                      <input
                        type="range"
                        className="export-slider"
                        min={0}
                        max={100}
                        step={1}
                        value={Math.round(activeMask.opacity * 100)}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Mask strength"}
                        onChange={e => updateSelectedMask({ opacity: Number(e.target.value) / 100 })}
                      />
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Invert</span>
                      <button
                        type="button"
                        className={`prop-toggle ${activeMask.inverted ? "on" : ""}`}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Keep the outside of the mask"}
                        onClick={() => updateSelectedMask({ inverted: !activeMask.inverted })}
                      >
                        {activeMask.inverted ? "On" : "Off"}
                      </button>
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Reset</span>
                      <button
                        type="button"
                        className="prop-toggle"
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Reset mask to defaults"}
                        onClick={() => updateSelectedMask({ ...DEFAULT_MASK })}
                      >
                        Reset
                      </button>
                    </div>
                  </div>
                )}

                {supportsTransition(selectedLayer) && (
                  <div className="prop-section">
                    <div className="prop-section-title">Transitions</div>
                    <div className="prop-row">
                      <span className="prop-label">In</span>
                      <select
                        className="prop-select"
                        value={transitionIn?.kind ?? ""}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Transition as the clip enters"}
                        onChange={e => {
                          const kind = e.target.value;
                          if (!kind) {
                            setTransition("in", null);
                            return;
                          }
                          setTransition("in", {
                            kind,
                            duration: transitionIn?.duration ?? DEFAULT_TRANSITION_DURATION,
                            easing: transitionIn?.easing ?? "Linear",
                          });
                        }}
                      >
                        {TRANSITION_KINDS.map(entry => (
                          <option key={entry.value} value={entry.value}>{entry.label}</option>
                        ))}
                      </select>
                    </div>
                    {transitionIn && (
                      <>
                        <div className="prop-row">
                          <span className="prop-label">Duration</span>
                          <input
                            type="number"
                            className="prop-number-input"
                            min={MIN_TRANSITION_DURATION}
                            max={Math.min(MAX_TRANSITION_DURATION, selectedLayer.duration)}
                            step={0.05}
                            value={
                              transitionDraft
                              && transitionDraft.layerId === selectedLayer.id
                              && transitionDraft.edge === "in"
                                ? transitionDraft.value
                                : transitionIn.duration
                            }
                            disabled={selectedLayer.locked}
                            title="In transition length in seconds"
                            onChange={e =>
                              changeTransitionDuration("in", selectedLayer, transitionIn, e.target.value)
                            }
                            onBlur={() => setTransitionDraft(null)}
                          />
                        </div>
                        <div className="prop-row">
                          <span className="prop-label">Easing</span>
                          <select
                            className="prop-select"
                            value={transitionIn.easing ?? "Linear"}
                            disabled={selectedLayer.locked}
                            title="In transition easing curve"
                            onChange={e => setTransition("in", { ...transitionIn, easing: e.target.value })}
                          >
                            {EASING_OPTIONS.map(option => (
                              <option key={option} value={option}>{option}</option>
                            ))}
                          </select>
                        </div>
                      </>
                    )}
                    <div className="prop-row">
                      <span className="prop-label">Out</span>
                      <select
                        className="prop-select"
                        value={transitionOut?.kind ?? ""}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Transition as the clip leaves"}
                        onChange={e => {
                          const kind = e.target.value;
                          if (!kind) {
                            setTransition("out", null);
                            return;
                          }
                          setTransition("out", {
                            kind,
                            duration: transitionOut?.duration ?? DEFAULT_TRANSITION_DURATION,
                            easing: transitionOut?.easing ?? "Linear",
                          });
                        }}
                      >
                        {TRANSITION_KINDS.map(entry => (
                          <option key={entry.value} value={entry.value}>{entry.label}</option>
                        ))}
                      </select>
                    </div>
                    {transitionOut && (
                      <>
                        <div className="prop-row">
                          <span className="prop-label">Duration</span>
                          <input
                            type="number"
                            className="prop-number-input"
                            min={MIN_TRANSITION_DURATION}
                            max={Math.min(MAX_TRANSITION_DURATION, selectedLayer.duration)}
                            step={0.05}
                            value={
                              transitionDraft
                              && transitionDraft.layerId === selectedLayer.id
                              && transitionDraft.edge === "out"
                                ? transitionDraft.value
                                : transitionOut.duration
                            }
                            disabled={selectedLayer.locked}
                            title="Out transition length in seconds"
                            onChange={e =>
                              changeTransitionDuration("out", selectedLayer, transitionOut, e.target.value)
                            }
                            onBlur={() => setTransitionDraft(null)}
                          />
                        </div>
                        <div className="prop-row">
                          <span className="prop-label">Easing</span>
                          <select
                            className="prop-select"
                            value={transitionOut.easing ?? "Linear"}
                            disabled={selectedLayer.locked}
                            title="Out transition easing curve"
                            onChange={e => setTransition("out", { ...transitionOut, easing: e.target.value })}
                          >
                            {EASING_OPTIONS.map(option => (
                              <option key={option} value={option}>{option}</option>
                            ))}
                          </select>
                        </div>
                      </>
                    )}
                  </div>
                )}

                {(selectedLayer.layerType === "Video" || selectedLayer.layerType === "Audio") && (
                  <div className="prop-section">
                    <div className="prop-section-title">Playback</div>
                    <div className="prop-row">
                      <span className="prop-label">Speed</span>
                      <input
                        type="number"
                        className="prop-number-input"
                        min={MIN_SPEED}
                        max={MAX_SPEED}
                        step={0.05}
                        value={
                          speedDraft && speedDraft.layerId === selectedLayer.id
                            ? speedDraft.value
                            : String(round(clampSpeed(selectedLayer.speed ?? 1), 2))
                        }
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Playback speed"}
                        onChange={e =>
                          setSpeedDraft({ layerId: selectedLayer.id, value: e.target.value })
                        }
                        onBlur={() => {
                          const draft = speedDraft;
                          setSpeedDraft(null);
                          if (!draft || draft.layerId !== selectedLayer.id) return;
                          const value = parseFloat(draft.value);
                          if (Number.isFinite(value)) setLayerSpeed(selectedLayer, value);
                        }}
                        onKeyDown={e => {
                          if (e.key === "Enter") e.currentTarget.blur();
                        }}
                      />
                    </div>
                    <div className="prop-preset-row">
                      {SPEED_PRESETS.map(preset => {
                        const active =
                          Math.abs(clampSpeed(selectedLayer.speed ?? 1) - preset) < 1e-6;
                        return (
                          <button
                            key={preset}
                            className={`prop-preset ${active ? "on" : ""}`}
                            disabled={selectedLayer.locked}
                            title={
                              selectedLayer.locked
                                ? "Layer is locked"
                                : `Set speed to ${preset}x`
                            }
                            onClick={() => {
                              setSpeedDraft(null);
                              setLayerSpeed(selectedLayer, preset);
                            }}
                          >
                            {preset}x
                          </button>
                        );
                      })}
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Source Range</span>
                      <span className="prop-value">
                        {`${round(selectedLayer.mediaOffset ?? 0, 2)}s–${round(
                          Math.min(
                            (selectedLayer.mediaOffset ?? 0) +
                              selectedLayer.duration * clampSpeed(selectedLayer.speed ?? 1),
                            selectedLayer.mediaDuration ?? Number.POSITIVE_INFINITY,
                          ),
                          2,
                        )}s of source`}
                      </span>
                    </div>
                  </div>
                )}

                {(selectedLayer.layerType === "Video" || selectedLayer.layerType === "Audio") && (
                  <div className="prop-section">
                    <div className="prop-section-title">Audio</div>
                    <div className="prop-row">
                      <span className="prop-label">Volume</span>
                      <span className="prop-value">
                        {Math.round(paramValueFor(selectedLayer, "volume", selectedLayer.volume ?? 1) * 100)}%
                        {paramAnimated(selectedLayer, "volume") ? " ◆" : ""}
                      </span>
                      <ParamKeyframeButton
                        active={paramKeyframeActive(selectedLayer, "volume")}
                        disabled={selectedLayer.locked}
                        title="Keyframe volume at playhead"
                        onClick={() => void toggleParamKeyframe(
                          selectedLayer,
                          "volume",
                          paramValueFor(selectedLayer, "volume", selectedLayer.volume ?? 1),
                        )}
                      />
                    </div>
                    <div className="prop-slider-row">
                      <input
                        type="range"
                        className="export-slider"
                        min={0}
                        max={2}
                        step={0.01}
                        value={paramValueFor(selectedLayer, "volume", selectedLayer.volume ?? 1)}
                        disabled={selectedLayer.locked}
                        onChange={e => {
                          const volume = Number(e.target.value);
                          // An animated parameter is driven by its curve; the
                          // static field would be ignored, so stage the drag and
                          // write a keyframe at the playhead on release.
                          if (paramAnimated(selectedLayer, "volume")) {
                            stageParam(selectedLayer, "volume", volume);
                            return;
                          }
                          updateLayerField(selectedLayer, { volume }, true);
                          sendAudioGains({ id: selectedLayer.id, volume });
                        }}
                        onPointerUp={() => void commitStagedParam(selectedLayer, "volume")}
                        onBlur={() => void commitStagedParam(selectedLayer, "volume")}
                      />
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Fade In</span>
                      <input
                        type="number"
                        className="prop-number-input"
                        min={0}
                        max={selectedLayer.duration}
                        step={0.05}
                        value={round(selectedLayer.fadeIn ?? 0, 2)}
                        disabled={selectedLayer.locked}
                        onChange={e => {
                          const fadeIn = Math.max(0, Number(e.target.value) || 0);
                          updateLayerField(selectedLayer, { fadeIn }, true);
                          sendAudioGains({ id: selectedLayer.id });
                        }}
                      />
                      <span className="prop-unit">s</span>
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Fade Out</span>
                      <input
                        type="number"
                        className="prop-number-input"
                        min={0}
                        max={selectedLayer.duration}
                        step={0.05}
                        value={round(selectedLayer.fadeOut ?? 0, 2)}
                        disabled={selectedLayer.locked}
                        onChange={e => {
                          const fadeOut = Math.max(0, Number(e.target.value) || 0);
                          updateLayerField(selectedLayer, { fadeOut }, true);
                          sendAudioGains({ id: selectedLayer.id });
                        }}
                      />
                      <span className="prop-unit">s</span>
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Pan</span>
                      <span className="prop-value">
                        {(() => {
                          const pan = Math.max(-1, Math.min(1, selectedLayer.pan ?? 0));
                          if (Math.abs(pan) < 0.01) return "Center";
                          const pct = Math.round(Math.abs(pan) * 100);
                          return pan < 0 ? `L ${pct}%` : `R ${pct}%`;
                        })()}
                      </span>
                    </div>
                    <div className="prop-slider-row">
                      <input
                        type="range"
                        className="export-slider"
                        min={-1}
                        max={1}
                        step={0.01}
                        value={selectedLayer.pan ?? 0}
                        disabled={selectedLayer.locked}
                        onChange={e => {
                          const pan = Number(e.target.value);
                          updateLayerField(selectedLayer, { pan }, true);
                          sendAudioGains({ id: selectedLayer.id });
                        }}
                      />
                    </div>
                    <div className="prop-row">
                      <span className="prop-label">Mute</span>
                      <button
                        className={`prop-toggle ${selectedLayer.muted ? "on" : ""}`}
                        disabled={selectedLayer.locked}
                        onClick={() => {
                          const muted = !selectedLayer.muted;
                          updateLayerField(selectedLayer, { muted });
                          sendAudioGains({ id: selectedLayer.id, muted });
                        }}
                      >
                        {selectedLayer.muted ? "Muted" : "On"}
                      </button>
                    </div>
                  </div>
                )}

                <div className="prop-section">
                  <div className="prop-section-title">Layer</div>
                  <div className="prop-row">
                    <span className="prop-label">Type</span>
                    <span className="prop-value">{selectedLayer.layerType}</span>
                  </div>
                  <div className="prop-row">
                    <span className="prop-label">Order</span>
                    <span className="prop-value">
                      <button
                        className="prop-mini-btn"
                        title="Send backward (Ctrl+[)"
                        disabled={selectedLayer.locked}
                        onClick={() => void moveLayerOrder(-1)}
                      >
                        ▼
                      </button>
                      <button
                        className="prop-mini-btn"
                        title="Bring forward (Ctrl+])"
                        disabled={selectedLayer.locked}
                        onClick={() => void moveLayerOrder(1)}
                      >
                        ▲
                      </button>
                    </span>
                  </div>
                  <div className="prop-row">
                    <span className="prop-label">Blend Mode</span>
                    <select
                      className="prop-select"
                      value={selectedLayer.blendMode}
                      disabled={selectedLayer.locked}
                      title={selectedLayer.locked ? "Layer is locked" : "Layer blend mode"}
                      onChange={e => updateLayerField(selectedLayer, { blendMode: e.target.value })}
                    >
                      {BLEND_MODES.map(mode => (
                        <option key={mode} value={mode}>{mode}</option>
                      ))}
                    </select>
                  </div>
                  <div className="prop-row">
                    <span className="prop-label">Label</span>
                    <span className="label-swatch-row">
                      {LABEL_COLORS.map(color => (
                        <button
                          key={color ?? "none"}
                          className={`label-swatch${(selectedLayer.labelColor ?? null) === color ? " active" : ""}${color === null ? " none" : ""}`}
                          style={color ? { background: color } : undefined}
                          title={color ? `Tag clip ${color}` : "Clear label colour"}
                          disabled={selectedLayer.locked}
                          onClick={() => updateLayerField(selectedLayer, { labelColor: color })}
                        >
                          {color === null ? "×" : ""}
                        </button>
                      ))}
                    </span>
                  </div>
                  {selectedLayer.layerType === "Shape" && (
                    <div className="prop-row">
                      <span className="prop-label">Shape</span>
                      <select
                        className="prop-select"
                        value={normalizeShapeType(selectedLayer.shapeType)}
                        disabled={selectedLayer.locked}
                        title={selectedLayer.locked ? "Layer is locked" : "Shape type"}
                        onChange={e => updateLayerField(selectedLayer, { shapeType: e.target.value })}
                      >
                        {SHAPE_TYPES.map(shape => (
                          <option key={shape.value} value={shape.value}>{shape.label}</option>
                        ))}
                      </select>
                    </div>
                  )}
                  <div className="prop-row">
                    <span className="prop-label">Locked</span>
                    <button
                      className={`prop-toggle ${selectedLayer.locked ? "on" : ""}`}
                      title={selectedLayer.locked ? "Unlock layer" : "Lock layer"}
                      onClick={() => toggleLayerFlag(selectedLayer, "locked")}
                    >
                      {selectedLayer.locked ? "🔒 Locked" : "🔓 Unlocked"}
                    </button>
                  </div>
                  <div className="prop-row">
                    <span className="prop-label">In Point</span>
                    <span className="prop-value">{round(selectedLayer.startTime, 2)}s</span>
                  </div>
                  <div className="prop-row">
                    <span className="prop-label">Duration</span>
                    <span className="prop-value">{round(selectedLayer.duration, 2)}s</span>
                  </div>
                  {(selectedLayer.layerType === "Video" || selectedLayer.layerType === "Audio") && (
                    <>
                      <div className="prop-row">
                        <span className="prop-label">Source In</span>
                        <input
                          type="number"
                          className="prop-number-input"
                          min={0}
                          step={0.05}
                          max={selectedLayer.mediaDuration ?? undefined}
                          value={trimFieldValue(selectedLayer.id, "in", sourceIn)}
                          disabled={selectedLayer.locked}
                          title={selectedLayer.locked ? "Layer is locked" : "Source in point"}
                          onChange={e =>
                            setTrimDraft({
                              layerId: selectedLayer.id,
                              field: "in",
                              value: e.target.value,
                            })
                          }
                          onBlur={() => commitTrimDraft(selectedLayer, "in")}
                          onKeyDown={e => {
                            if (e.key === "Enter") e.currentTarget.blur();
                          }}
                        />
                      </div>
                      <div className="prop-row">
                        <span className="prop-label">Source Out</span>
                        <input
                          type="number"
                          className="prop-number-input"
                          min={0}
                          step={0.05}
                          max={selectedLayer.mediaDuration ?? undefined}
                          value={trimFieldValue(selectedLayer.id, "out", sourceOut)}
                          disabled={selectedLayer.locked}
                          title={selectedLayer.locked ? "Layer is locked" : "Source out point"}
                          onChange={e =>
                            setTrimDraft({
                              layerId: selectedLayer.id,
                              field: "out",
                              value: e.target.value,
                            })
                          }
                          onBlur={() => commitTrimDraft(selectedLayer, "out")}
                          onKeyDown={e => {
                            if (e.key === "Enter") e.currentTarget.blur();
                          }}
                        />
                      </div>
                      <div className="prop-row">
                        <span className="prop-label">Source Length</span>
                        <span className="prop-value">
                          {selectedLayer.mediaDuration != null
                            ? `${round(selectedLayer.mediaDuration, 2)}s`
                            : "unknown"}
                        </span>
                      </div>
                    </>
                  )}
                  <div className="prop-row">
                    <span className="prop-label">Keyframes</span>
                    <span className="prop-value">{keyframeTimes(selectedLayer).length}</span>
                  </div>
                </div>
              </div>
            ) : (
              <div className="empty-state">
                <p>Select a layer to edit properties</p>
              </div>
            )}
          </div>
          )}
          {inspectorTab === "effects" && (
          <div className="effects-panel">
            <div className="panel-header">
              <span>Effects &amp; Presets</span>
            </div>
            <div className="effect-scope-row">
              <span className="effect-scope-label">Target</span>
              <div className="effect-scope-buttons">
                <button
                  className={`effect-scope-btn ${effectScope === "project" ? "active" : ""}`}
                  onClick={() => setEffectScope("project")}
                  title="Apply effects to the whole composition"
                >
                  Project
                </button>
                <button
                  className={`effect-scope-btn ${effectScope === "layer" ? "active" : ""}`}
                  disabled={!selectedLayer}
                  onClick={() => setEffectScope("layer")}
                  title={selectedLayer ? `Apply effects to ${selectedLayer.name}` : "Select a layer first"}
                >
                  Selected layer
                </button>
              </div>
            </div>

            <div className="applied-effects-list">
              <div className="prop-section-title">
                Applied Effects · {effectScope === "layer" ? (selectedLayer?.name ?? "Selected layer") : "Project"}
              </div>
              {activeEffects.length === 0 ? (
                <div className="small-empty">
                  No {effectScope === "layer" ? "layer" : "project"} effects — pick a preset below.
                </div>
              ) : (
                activeEffects.map((effect, effectIndex) => {
                  const schema = EFFECT_PARAMS[effect.effectId];
                  const lockedEffect = effectScope === "layer" && !!selectedLayer?.locked;
                  return (
                    <div key={effect.id} className={`applied-effect ${effect.enabled ? "" : "disabled"}`}>
                      <button
                        className="ae-toggle"
                        title={effect.enabled ? "Disable" : "Enable"}
                        disabled={lockedEffect}
                        onClick={() => toggleEffect(effect.id)}
                      >
                        {effect.enabled ? "●" : "○"}
                      </button>
                      <span className="ae-name">{effect.effectId.replace(/_/g, " ")}</span>
                      <button
                        className="ae-move"
                        title="Move earlier"
                        disabled={lockedEffect || effectIndex === 0}
                        onClick={() => moveEffect(effect.id, -1)}
                      >↑</button>
                      <button
                        className="ae-move"
                        title="Move later"
                        disabled={lockedEffect || effectIndex === activeEffects.length - 1}
                        onClick={() => moveEffect(effect.id, 1)}
                      >↓</button>
                      <button
                        className="ae-dup"
                        title="Duplicate this effect"
                        disabled={lockedEffect}
                        onClick={() => { void duplicateEffect(effect.id); }}
                      >⧉</button>
                      <button
                        className="ae-remove"
                        title="Remove"
                        disabled={lockedEffect}
                        onClick={() => removeEffect(effect.id)}
                      >×</button>
                      {effect.effectId === "curves" ? (
                        <CurveEffectEditor
                          params={effect.params ?? {}}
                          disabled={effectScope === "layer" && !!selectedLayer?.locked}
                          onChange={(key, value) =>
                            void setEffectTextParam(effect.id, key, value)
                          }
                        />
                      ) : schema && schema.length > 0 ? (
                        <div className="ae-params">
                          {schema.map(param => {
                            const val = (effect.params?.[param.key] as number) ?? param.default;
                            const target = paramTargetFor(effect.effectId, param.key);
                            const shown = selectedLayer
                              ? paramValueFor(selectedLayer, target, val)
                              : val;
                            const animated = !!selectedLayer && paramAnimated(selectedLayer, target);
                            return (
                              <div className="ae-param-row" key={param.key}>
                                <label className="ae-param-label">{param.label}</label>
                                <input
                                  type="range"
                                  className="ae-slider"
                                  min={param.min}
                                  max={param.max}
                                  step={param.step}
                                  value={shown}
                                  disabled={effectScope === "layer" && !!selectedLayer?.locked}
                                  onChange={e => {
                                    const value = Number(e.target.value);
                                    // An animated parameter is driven by its
                                    // curve; writing the static value on each
                                    // drag tick would only spam undo history.
                                    if (animated && selectedLayer) {
                                      stageParam(selectedLayer, target, value);
                                      return;
                                    }
                                    setEffectParam(effect.id, param.key, value);
                                  }}
                                  onPointerUp={() => {
                                    if (selectedLayer) void commitStagedParam(selectedLayer, target);
                                  }}
                                  onBlur={() => {
                                    if (selectedLayer) void commitStagedParam(selectedLayer, target);
                                  }}
                                />
                                <span className="ae-param-value">
                                  {round(shown, 2)}{animated ? " ◆" : ""}
                                </span>
                                {selectedLayer && (
                                  <ParamKeyframeButton
                                    active={paramKeyframeActive(selectedLayer, target)}
                                    disabled={!!selectedLayer.locked}
                                    title={`Keyframe ${param.label} at playhead`}
                                    onClick={() => void toggleParamKeyframe(
                                      selectedLayer,
                                      target,
                                      shown,
                                    )}
                                  />
                                )}
                              </div>
                            );
                          })}
                        </div>
                      ) : (
                        <div className="ae-no-params">no parameters</div>
                      )}
                      {effect.effectId === "lut" && (
                        <div className="ae-lut-row">
                          <span className="ae-param-label">LUT File</span>
                          <input
                            className="ae-text-input"
                            type="text"
                            readOnly
                            value={String(effect.params?.path ?? "")}
                            placeholder="No .cube loaded"
                            title={String(effect.params?.path ?? "") || "Choose a .cube file"}
                          />
                          <button
                            className="ae-browse"
                            disabled={lockedEffect}
                            onClick={() => { void chooseLut(effect.id); }}
                          >
                            Browse…
                          </button>
                        </div>
                      )}
                    </div>
                  );
                })
              )}
            </div>

            <div className="effect-browser">
              <input
                className="effect-search"
                type="text"
                placeholder="Search effects…"
                value={effectQuery}
                onChange={e => setEffectQuery(e.target.value)}
              />
              <div className="effect-cats">
                {EFFECT_CATEGORIES.map(category => (
                  <button
                    key={category}
                    className={`effect-cat ${effectCategory === category ? "active" : ""}`}
                    onClick={() => setEffectCategory(category)}
                  >
                    {category}
                  </button>
                ))}
              </div>
            </div>

            <div className="effects-grid">
              {filteredEffects.length === 0 ? (
                <div className="small-empty">
                  No effects match{" "}
                  {effectQuery.trim() ? `“${effectQuery.trim()}”` : "this category"}.
                  <button
                    className="effect-clear-filter"
                    onClick={() => {
                      setEffectQuery("");
                      setEffectCategory("All");
                    }}
                  >
                    Clear filters
                  </button>
                </div>
              ) : (
                filteredEffects.map(entry => {
                  const favorite = effectFavorites.includes(entry.name);
                  const chipDisabled =
                    effectScope === "layer" && (!selectedLayer || selectedLayer.locked);
                  return (
                    <div key={entry.name} className="effect-chip">
                      <span
                        className={`effect-thumb thumb-${entry.category.toLowerCase()}`}
                        aria-hidden="true"
                      >
                        <IconEffect />
                      </span>
                      <button
                        className="effect-chip-main"
                        onClick={() => applyEffect(entry.name)}
                        disabled={chipDisabled}
                        title={
                          effectScope === "layer" && selectedLayer?.locked
                            ? "Layer is locked"
                            : `Apply ${entry.name}`
                        }
                      >
                        <IconEffect />
                        <span>{entry.name}</span>
                      </button>
                      <button
                        className={`effect-fav ${favorite ? "active" : ""}`}
                        title={favorite ? "Remove from favourites" : "Add to favourites"}
                        aria-pressed={favorite}
                        onClick={() => toggleEffectFavorite(entry.name)}
                      >
                        {favorite ? "★" : "☆"}
                      </button>
                    </div>
                  );
                })
              )}
            </div>
          </div>
          )}
          </div>
        </aside>
      </div>

      {/* ═══ Project Settings Modal ═══ */}
      {appSettingsModal}

      {showProjectSettings && (
        <div className="modal-backdrop" onClick={() => setShowProjectSettings(false)}>
          <div
            className="modal project-settings-modal"
            onClick={e => e.stopPropagation()}
            onKeyDown={e => {
              if (e.key === "Enter" && e.target instanceof HTMLInputElement) {
                e.preventDefault();
                void applyProjectSettings();
              }
            }}
          >
            <div className="modal-header">
              <span>Project Settings</span>
              <button className="modal-close" onClick={() => setShowProjectSettings(false)} aria-label="Close"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round"><path d="M6 6l12 12M18 6 6 18"/></svg></button>
            </div>
            <div className="modal-body">
              <div className="np-section">
                <label className="np-label" htmlFor="settings-name">Project Name</label>
                <input
                  id="settings-name"
                  className="np-input"
                  type="text"
                  maxLength={80}
                  value={settingsName}
                  onChange={e => setSettingsName(e.target.value)}
                  autoFocus
                />
              </div>
              <div className="np-section">
                <label className="np-label">Composition</label>
                <div className="np-grid">
                  <div className="np-field">
                    <label>Width (px)</label>
                    <input
                      type="number"
                      min={16}
                      max={7680}
                      value={settingsWidth}
                      onChange={e => setSettingsWidth(e.target.value)}
                      className="np-input"
                      aria-label="Composition width in pixels"
                    />
                  </div>
                  <div className="np-field">
                    <label>Height (px)</label>
                    <input
                      type="number"
                      min={16}
                      max={4320}
                      value={settingsHeight}
                      onChange={e => setSettingsHeight(e.target.value)}
                      className="np-input"
                      aria-label="Composition height in pixels"
                    />
                  </div>
                  <div className="np-field">
                    <label>Frame Rate (fps)</label>
                    <input
                      type="number"
                      min={1}
                      max={240}
                      value={settingsFps}
                      onChange={e => setSettingsFps(e.target.value)}
                      className="np-input"
                      aria-label="Composition frame rate in frames per second"
                    />
                  </div>
                  <div className="np-field">
                    <label>Duration (s)</label>
                    <input
                      type="number"
                      min={0.5}
                      max={9999}
                      step={0.1}
                      value={settingsDuration}
                      onChange={e => setSettingsDuration(e.target.value)}
                      className="np-input"
                      aria-label="Composition duration in seconds"
                    />
                  </div>
                </div>
              </div>
              <p className="settings-note">
                Changing resolution, frame rate or duration does not rescale or
                retime existing layers.
              </p>
              {settingsError && <div className="settings-error">{settingsError}</div>}
            </div>
            <div className="modal-footer">
              <button className="btn-ghost" onClick={() => setShowProjectSettings(false)}>Cancel</button>
              <button className="btn-primary" onClick={() => { void applyProjectSettings(); }}>Apply</button>
            </div>
          </div>
        </div>
      )}

      {/* ═══ Export Modal ═══ */}
      {exportOpen && (
        <div className="modal-overlay" onClick={() => { if (!exportRunning) setExportOpen(false); }}>
          <div className="modal export-modal" onClick={e => e.stopPropagation()}>
            <div className="modal-header">
              <span>{exportAudioOnly ? "Export Audio" : "Export Video"}</span>
              <button className="modal-close" onClick={() => { if (!exportRunning) setExportOpen(false); }} aria-label="Close"><svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.8" strokeLinecap="round"><path d="M6 6l12 12M18 6 6 18"/></svg></button>
            </div>
            <div className="modal-body">
              <div className="export-field">
                <label>Output file</label>
                <div className="export-path-row">
                  <input
                    className="export-path-input"
                    value={exportPath}
                    placeholder="Choose output path…"
                    readOnly
                    onClick={pickExportPath}
                    title="Click to choose a file"
                  />
                  <button className="btn-secondary btn-sm" onClick={pickExportPath}>Browse</button>
                </div>
              </div>

              <div className="export-field">
                <label>Quality preset</label>
                <div className="quality-options">
                  {(Object.entries(EXPORT_QUALITY) as [ExportQuality, typeof EXPORT_QUALITY["high"]][]).map(([key, q]) => (
                    <button
                      key={key}
                      className={`quality-btn ${exportQuality === key ? "active" : ""}`}
                      onClick={() => chooseExportQuality(key)}
                      title={`${q.label}: ${exportCodec === "hevc" ? "HEVC" : "H.264"} encoded by Windows Media Foundation`}
                    >
                      <span className="quality-label">{q.label}</span>
                      <span className="quality-meta">{exportCodec === "hevc" ? "HEVC" : "H.264"} · MP4</span>
                    </button>
                  ))}
                </div>
              </div>

              <div className="export-field">
                <label>Video codec</label>
                <select
                  className="prop-select"
                  value={exportCodec}
                  onChange={e => chooseExportCodec(e.target.value as ExportCodec)}
                >
                  <option value="h264">H.264 / AVC (always available)</option>
                  <option value="hevc">HEVC / H.265 (falls back to H.264 if unsupported)</option>
                </select>
              </div>

              <div className="export-field">
                <label>Bitrate (Mbps, empty = automatic)</label>
                <input
                  className="export-path-input"
                  type="number"
                  min={1}
                  max={100}
                  step={0.5}
                  placeholder="Auto"
                  value={exportBitrate}
                  onChange={e => changeExportBitrate(e.target.value)}
                  title="Average bitrate between 1 and 100 Mbps; empty keeps the quality-derived rate"
                />
                {estimatedExportMb !== null && exportBitrateMbps !== null && (
                  <div
                    className="export-estimate"
                    title="Estimated output size from the chosen video bitrate plus 0.192 Mbps AAC audio, multiplied by the composition duration. Actual size varies by encoder."
                  >
                    ≈ {estimatedExportMb.toFixed(1)} MB at {exportBitrateMbps} Mbps
                    {exportAudio ? " + AAC" : ""}
                  </div>
                )}
              </div>

              <div className="export-field">
                <label>Resolution scale: {exportScale.toFixed(1)}× ({Math.round(comp.width * exportScale)} × {Math.round(comp.height * exportScale)})</label>
                <input
                  type="range"
                  min={0.1}
                  max={2.0}
                  step={0.1}
                  value={exportScale}
                  onChange={e => changeExportScale(Number(e.target.value))}
                  className="export-slider"
                />
              </div>

              <div className="export-field">
                <label className="export-checkbox">
                  <input
                    type="checkbox"
                    checked={exportAudio}
                    onChange={e => toggleExportAudio(e.target.checked)}
                    disabled={exportAudioOnly}
                  />
                  Include audio (AAC stereo)
                </label>
              </div>

              <div className="export-field">
                <label className="export-checkbox">
                  <input
                    type="checkbox"
                    checked={exportAudioOnly}
                    disabled={exportRunning}
                    onChange={e => toggleExportAudioOnly(e.target.checked)}
                  />
                  Audio only (PCM .wav)
                </label>
              </div>

              {exportAudioOnly && (
                <div className="export-field">
                  <label>WAV format</label>
                  <div className="export-path-row">
                    <select
                      className="prop-select"
                      value={exportWavRate}
                      disabled={exportRunning}
                      onChange={e => changeWavRate(Number(e.target.value))}
                      title="PCM sample rate written to the .wav file"
                    >
                      <option value={44100}>44.1 kHz</option>
                      <option value={48000}>48 kHz</option>
                      <option value={96000}>96 kHz</option>
                    </select>
                    <select
                      className="prop-select"
                      value={exportWavBits}
                      disabled={exportRunning}
                      onChange={e => changeWavBits(Number(e.target.value) === 24 ? 24 : 16)}
                      title="PCM bit depth written to the .wav file"
                    >
                      <option value={16}>16-bit PCM</option>
                      <option value={24}>24-bit PCM</option>
                    </select>
                  </div>
                </div>
              )}

              {activePrecomp && (
                <div className="export-field">
                  <label className="export-checkbox" title="Render the composition you are editing instead of the main timeline">
                    <input
                      type="checkbox"
                      checked={exportPrecomp}
                      disabled={exportRunning}
                      onChange={e => setExportPrecomp(e.target.checked)}
                    />
                    Export “{activePrecomp.name}” instead of the main timeline
                  </label>
                </div>
              )}

              {!exportAudioOnly && (
                <div className="export-field">
                  <label>Frame rate</label>
                  <div className="export-path-row">
                    <select
                      className="prop-select"
                      value={exportFps}
                      disabled={exportRunning}
                      onChange={e => chooseExportFps(e.target.value as ExportFpsChoice)}
                      title="Exports at this rate without changing the project fps"
                    >
                      <option value="project">Project ({round(project.composition.fps, 2)} fps)</option>
                      <option value="24">24 fps</option>
                      <option value="25">25 fps</option>
                      <option value="30">30 fps</option>
                      <option value="50">50 fps</option>
                      <option value="60">60 fps</option>
                      <option value="custom">Custom…</option>
                    </select>
                    {exportFps === "custom" && (
                      <input
                        className="export-path-input"
                        type="number"
                        min={EXPORT_MIN_FPS}
                        max={EXPORT_MAX_FPS}
                        step={0.01}
                        placeholder="fps"
                        value={exportFpsCustom}
                        disabled={exportRunning}
                        onChange={e => changeExportFpsCustom(e.target.value)}
                      />
                    )}
                  </div>
                </div>
              )}

              <div className="export-field">
                <label>
                  Export range
                  {rangeStart !== null || rangeEnd !== null
                    ? `: ${round(rangeStart ?? 0, 2)}s – ${round(rangeEnd ?? project.composition.duration, 2)}s`
                    : " (full composition)"}
                </label>
                <div className="export-path-row">
                  <input
                    className="export-path-input"
                    type="number"
                    min={0}
                    max={project.composition.duration}
                    step={0.01}
                    placeholder="In"
                    value={rangeStart ?? ""}
                    disabled={exportRunning}
                    onChange={e => setRangeStart(clampRangeSeconds(Number(e.target.value), project.composition.duration))}
                  />
                  <input
                    className="export-path-input"
                    type="number"
                    min={0}
                    max={project.composition.duration}
                    step={0.01}
                    placeholder="Out"
                    value={rangeEnd ?? ""}
                    disabled={exportRunning}
                    onChange={e => setRangeEnd(clampRangeSeconds(Number(e.target.value), project.composition.duration))}
                  />
                  <button
                    className="btn-secondary btn-sm"
                    disabled={exportRunning || (rangeStart === null && rangeEnd === null)}
                    onClick={clearRange}
                  >
                    Clear
                  </button>
                </div>
                <div className="export-estimate">Press I / O on the timeline to set in / out at the playhead.</div>
              </div>

              <div className="export-remembered">Settings are remembered for the next export</div>

              {exportProgress && (
                <div className="export-progress-wrap">
                  <div className="export-progress-bar">
                    <div
                      className="export-progress-fill"
                      style={{ width: `${exportProgress.total > 0 ? (exportProgress.frame / exportProgress.total) * 100 : 0}%` }}
                    />
                  </div>
                  <div className="export-progress-label">
                    {exportProgress.phase === "done"
                      ? "Done"
                      : exportProgress.phase === "canceling"
                      ? "Canceling…"
                      : `Rendering ${exportProgress.frame} / ${exportProgress.total} frames`}
                    {exportError && <span className="export-error-text"> — {exportError}</span>}
                  </div>
                </div>
              )}

              {exportFallback && (
                <div className="export-fallback-note">{exportFallback}</div>
              )}

              {exportJobs.length > 0 && (
                <div className="export-jobs">
                  <div className="export-jobs-title">Recent exports</div>
                  {exportJobs.map(job => (
                    <div key={job.id} className={`export-job-row ${job.status}`}>
                      <span className="job-status-icon">
                        {job.status === "done" ? "✓" : job.status === "cancelled" ? "✗" : "!"}
                      </span>
                      <span className="job-path">{job.path.split(/[\\/]/).pop()}</span>
                      <span className="job-meta">{job.width}×{job.height} · {job.frames}f{job.codec ? ` · ${job.codec}` : ""}</span>
                    </div>
                  ))}
                </div>
              )}
            </div>
            <div className="modal-footer">
              <button
                className="export-reset"
                onClick={resetExportSettings}
                disabled={exportRunning}
                title="Restore scale, quality, audio, codec, and bitrate defaults"
              >
                Reset to defaults
              </button>
              <button
                className="btn-secondary"
                onClick={() => setExportOpen(false)}
                disabled={exportRunning}
              >
                Close
              </button>
              {exportRunning ? (
                <button className="btn-danger" onClick={cancelExport}>Cancel</button>
              ) : (
                <button className="btn-primary" onClick={startExport} disabled={!exportPath.trim()}>
                  {exportAudioOnly ? "Export WAV" : "Export MP4"}
                </button>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}

// ─── Sub-components ──────────────────────────────────────────────────────────
// ── Tone curve editor ────────────────────────────────────────────────────────
// The renderer stores curves as `"x,y;x,y;..."` text parameters (`curve` for
// luma and `curve_r/g/b` for channels). Points are normalised to 0..1 so the
// same string works at any composition size.
type CurvePoint = { x: number; y: number };

const CURVE_CHANNELS = [
  { key: "curve", label: "RGB", color: "#e6ebe8" },
  { key: "curve_r", label: "R", color: "#ff7f7f" },
  { key: "curve_g", label: "G", color: "#6fdd8b" },
  { key: "curve_b", label: "B", color: "#74a8ff" },
] as const;
type CurveChannel = (typeof CURVE_CHANNELS)[number]["key"];

const CURVE_PRESETS: { label: string; points: CurvePoint[] }[] = [
  { label: "Linear", points: [{ x: 0, y: 0 }, { x: 1, y: 1 }] },
  {
    label: "S-Curve",
    points: [
      { x: 0, y: 0 },
      { x: 0.25, y: 0.18 },
      { x: 0.75, y: 0.82 },
      { x: 1, y: 1 },
    ],
  },
  { label: "Bright", points: [{ x: 0, y: 0.04 }, { x: 0.5, y: 0.62 }, { x: 1, y: 1 }] },
  { label: "Faded", points: [{ x: 0, y: 0.12 }, { x: 0.5, y: 0.54 }, { x: 1, y: 0.94 }] },
];

function curveClamp01(value: number): number {
  return Math.min(1, Math.max(0, value));
}

/** Parse `"x,y;..."` into sorted points with forced 0/1 endpoints. */
function parseCurveText(text: unknown): CurvePoint[] {
  const parsed: CurvePoint[] = [];
  if (typeof text === "string") {
    for (const part of text.split(";")) {
      const [rawX, rawY] = part.split(",");
      const x = Number(rawX);
      const y = Number(rawY);
      if (Number.isFinite(x) && Number.isFinite(y)) {
        parsed.push({ x: curveClamp01(x), y: curveClamp01(y) });
      }
    }
  }
  parsed.sort((a, b) => a.x - b.x);
  const unique: CurvePoint[] = [];
  for (const point of parsed) {
    const last = unique[unique.length - 1];
    if (last && Math.abs(last.x - point.x) < 1e-4) {
      unique[unique.length - 1] = point;
    } else {
      unique.push(point);
    }
  }
  if (unique.length < 2) return [{ x: 0, y: 0 }, { x: 1, y: 1 }];
  if (unique[0].x > 0) unique.unshift({ x: 0, y: unique[0].y });
  if (unique[unique.length - 1].x < 1) {
    unique.push({ x: 1, y: unique[unique.length - 1].y });
  }
  return unique;
}

function formatCurveText(points: CurvePoint[]): string {
  return points.map(point => `${round(point.x, 4)},${round(point.y, 4)}`).join(";");
}

/** Master curve for an effect saved before the editor existed: sample the old
 * shadows/midtones/highlights weights so the drawn line matches the render. */
function masterCurvePoints(params: Record<string, unknown>): CurvePoint[] {
  if (typeof params.curve === "string") return parseCurveText(params.curve);
  const shadows = Number(params.shadows ?? 0);
  const midtones = Number(params.midtones ?? 0);
  const highlights = Number(params.highlights ?? 0);
  const legacy = [shadows, midtones, highlights];
  if (!legacy.some(value => Number.isFinite(value) && value !== 0)) {
    return [{ x: 0, y: 0 }, { x: 1, y: 1 }];
  }
  return Array.from({ length: 9 }, (_, index) => {
    const x = index / 8;
    const y =
      x +
      0.5 *
        (shadows * (1 - x) * (1 - x) +
          midtones * 4 * x * (1 - x) +
          highlights * x * x);
    return { x, y: curveClamp01(y) };
  });
}

function curvePointsFor(params: Record<string, unknown>, channel: CurveChannel): CurvePoint[] {
  return channel === "curve" ? masterCurvePoints(params) : parseCurveText(params[channel]);
}

/** The renderer's monotone Hermite, sampled for the SVG preview path. */
function sampleCurve(points: CurvePoint[], steps = 64): CurvePoint[] {
  if (points.length < 2) return points;
  const slopes = points.slice(1).map((point, index) => {
    const width = point.x - points[index].x;
    return width > 1e-9 ? (point.y - points[index].y) / width : 0;
  });
  const tangents = new Array<number>(points.length).fill(0);
  tangents[0] = slopes[0];
  tangents[points.length - 1] = slopes[slopes.length - 1];
  for (let index = 1; index < points.length - 1; index += 1) {
    const before = slopes[index - 1];
    const after = slopes[index];
    const tangent = before * after <= 0 ? 0 : (before + after) / 2;
    const limit = 3 * Math.min(Math.abs(before), Math.abs(after));
    tangents[index] = Math.max(-limit, Math.min(limit, tangent));
  }
  const samples: CurvePoint[] = [];
  let segment = 0;
  for (let step = 0; step <= steps; step += 1) {
    const x = step / steps;
    while (segment + 2 < points.length && x > points[segment + 1].x) segment += 1;
    const a = points[segment];
    const b = points[segment + 1];
    const width = Math.max(1e-9, b.x - a.x);
    const t = curveClamp01((x - a.x) / width);
    const t2 = t * t;
    const t3 = t2 * t;
    const y =
      (2 * t3 - 3 * t2 + 1) * a.y +
      (t3 - 2 * t2 + t) * width * tangents[segment] +
      (-2 * t3 + 3 * t2) * b.y +
      (t3 - t2) * width * tangents[segment + 1];
    samples.push({ x, y: curveClamp01(y) });
  }
  return samples;
}

function CurveEffectEditor({
  params,
  disabled,
  onChange,
}: {
  params: Record<string, unknown>;
  disabled: boolean;
  onChange: (key: string, value: string) => void;
}) {
  const [channel, setChannel] = useState<CurveChannel>("curve");
  const [draft, setDraft] = useState<CurvePoint[] | null>(null);
  const [dragging, setDragging] = useState<number | null>(null);
  const svgRef = useRef<SVGSVGElement>(null);
  const lastSentRef = useRef("");
  const lastPushRef = useRef(0);
  const points = draft ?? curvePointsFor(params, channel);
  const activeChannel = CURVE_CHANNELS.find(entry => entry.key === channel) ?? CURVE_CHANNELS[0];

  // Undo/redo swaps `params` back to an earlier curve. Resync the sent-text
  // guard so re-drawing the same shape after an undo is not skipped as a
  // duplicate write.
  useEffect(() => {
    lastSentRef.current = `${channel}|${formatCurveText(curvePointsFor(params, channel))}`;
  }, [params, channel]);

  const push = (next: CurvePoint[]) => {
    const text = formatCurveText(next);
    const key = `${channel}|${text}`;
    if (key === lastSentRef.current) return;
    lastSentRef.current = key;
    onChange(channel, text);
  };

  const localPoint = (event: { clientX: number; clientY: number }) => {
    const rect = svgRef.current?.getBoundingClientRect();
    if (!rect || rect.width === 0 || rect.height === 0) return { x: 0, y: 0 };
    return {
      x: curveClamp01((event.clientX - rect.left) / rect.width),
      y: curveClamp01(1 - (event.clientY - rect.top) / rect.height),
    };
  };

  const startDrag = (index: number) => (event: ReactPointerEvent<SVGCircleElement>) => {
    if (disabled || event.button !== 0) return;
    // No preventDefault here: cancelling pointerdown suppresses the
    // compatibility click/dblclick events, and double-click is how a point is
    // removed. `touch-action: none` already keeps touch drags from scrolling.
    event.stopPropagation();
    event.currentTarget.setPointerCapture(event.pointerId);
    lastSentRef.current = `${channel}|${formatCurveText(points)}`;
    setDragging(index);
    setDraft(points.map(point => ({ ...point })));
  };

  const moveDrag = (event: ReactPointerEvent<SVGCircleElement>) => {
    if (dragging === null || !draft) return;
    const next = draft.map(point => ({ ...point }));
    const target = localPoint(event);
    const isFirst = dragging === 0;
    const isLast = dragging === next.length - 1;
    const x = isFirst
      ? 0
      : isLast
        ? 1
        : Math.min(
            next[dragging + 1].x - 0.005,
            Math.max(next[dragging - 1].x + 0.005, target.x),
          );
    next[dragging] = { x, y: target.y };
    setDraft(next);
    // Persist during the drag so the preview follows, throttled so a fast
    // drag does not queue a backend write per pixel. The backend coalesces
    // the burst into one undo step.
    const now = performance.now();
    if (now - lastPushRef.current >= 60) {
      lastPushRef.current = now;
      push(next);
    }
  };

  const endDrag = () => {
    // Flush the final position in case the throttle skipped it.
    if (draft) push(draft);
    setDragging(null);
    setDraft(null);
  };

  const addOrRemovePoint = (event: ReactMouseEvent<SVGSVGElement>) => {
    if (disabled) return;
    const target = localPoint(event);
    const nearest = points.findIndex(
      point => Math.hypot(point.x - target.x, point.y - target.y) < 0.045,
    );
    if (nearest >= 0) {
      if (nearest === 0 || nearest === points.length - 1) return;
      push(points.filter((_, index) => index !== nearest));
      return;
    }
    push([...points, target].sort((a, b) => a.x - b.x));
  };

  const applyPreset = (preset: CurvePoint[]) => {
    if (disabled) return;
    setDragging(null);
    setDraft(null);
    push(preset);
  };

  const path = sampleCurve(points, 64)
    .map((point, index) => `${index === 0 ? "M" : "L"}${point.x.toFixed(4)} ${(1 - point.y).toFixed(4)}`)
    .join(" ");

  return (
    <div className="curve-editor">
      <div className="curve-head">
        <div className="curve-tabs" role="tablist" aria-label="Curve channel">
          {CURVE_CHANNELS.map(entry => (
            <button
              key={entry.key}
              role="tab"
              aria-selected={entry.key === channel}
              className={`curve-tab ${entry.key === channel ? "active" : ""}`}
              style={entry.key === channel ? { color: entry.color } : undefined}
              onClick={() => {
                setChannel(entry.key);
                setDragging(null);
                setDraft(null);
              }}
            >
              {entry.label}
            </button>
          ))}
        </div>
        <button
          className="curve-reset"
          disabled={disabled}
          onClick={() => applyPreset([{ x: 0, y: 0 }, { x: 1, y: 1 }])}
        >
          Reset
        </button>
      </div>
      <svg
        ref={svgRef}
        className={`curve-canvas ${disabled ? "disabled" : ""}`}
        viewBox="0 0 1 1"
        preserveAspectRatio="none"
        onDoubleClick={addOrRemovePoint}
        role="img"
        aria-label={`Tone curve for ${activeChannel.label}`}
      >
        <path
          className="curve-grid"
          d="M0.25 0V1M0.5 0V1M0.75 0V1M0 0.25H1M0 0.5H1M0 0.75H1"
          vectorEffect="non-scaling-stroke"
        />
        <path className="curve-diagonal" d="M0 1L1 0" vectorEffect="non-scaling-stroke" />
        <path
          className="curve-line"
          d={path}
          style={{ stroke: activeChannel.color }}
          vectorEffect="non-scaling-stroke"
        />
        {points.map((point, index) => (
          <circle
            key={index}
            className={`curve-point ${dragging === index ? "dragging" : ""}`}
            cx={point.x}
            cy={1 - point.y}
            r={0.028}
            vectorEffect="non-scaling-stroke"
            style={{ fill: activeChannel.color }}
            onPointerDown={startDrag(index)}
            onPointerMove={moveDrag}
            onPointerUp={endDrag}
            onPointerCancel={endDrag}
            onDoubleClick={event => {
              event.stopPropagation();
              if (disabled || index === 0 || index === points.length - 1) return;
              push(points.filter((_, pointIndex) => pointIndex !== index));
            }}
          />
        ))}
      </svg>
      <div className="curve-presets">
        {CURVE_PRESETS.map(preset => (
          <button
            key={preset.label}
            className="curve-preset"
            disabled={disabled}
            onClick={() => applyPreset(preset.points)}
          >
            {preset.label}
          </button>
        ))}
      </div>
      <div className="curve-hint">
        Drag points · double-click to add · double-click a point to remove
      </div>
    </div>
  );
}

// Small diamond toggle used next to numeric effect sliders and the layer volume
// slider. Mirrors the transform keyframe button (`kf-btn`).
function ParamKeyframeButton({
  active,
  disabled,
  title,
  onClick,
}: {
  active: boolean;
  disabled?: boolean;
  title: string;
  onClick: () => void;
}) {
  return (
    <button
      className={`kf-btn ${active ? "has-kf" : ""}`}
      title={disabled ? "Layer is locked" : title}
      disabled={disabled}
      onClick={onClick}
    >
      ◆
    </button>
  );
}

function PropertyRow({
  label,
  value,
  onKeyframe,
  hasKeyframes,
  disabled,
}: {
  label: string;
  value: string;
  onKeyframe?: () => void;
  hasKeyframes?: boolean;
  disabled?: boolean;
}) {
  return (
    <div className="prop-row">
      <span className="prop-label">{label}</span>
      <span className="prop-value">{value}</span>
      {onKeyframe && (
        <button
          className={`kf-btn ${hasKeyframes ? "has-kf" : ""}`}
          title={disabled ? "Layer is locked" : `Add keyframe for ${label} at playhead`}
          disabled={disabled}
          onClick={onKeyframe}
        >
          ◆
        </button>
      )}
    </div>
  );
}

function KeyframeEditor({
  property,
  keyframes,
  onUpdate,
  onRemove,
  disabled,
}: {
  property: AnimProperty;
  keyframes: Keyframe<Point>[] | Keyframe<number>[];
  onUpdate: (time: number, patch: KeyframePatch) => void;
  onRemove: (time: number) => void;
  disabled?: boolean;
}) {
  if (keyframes.length === 0) return null;
  const isPoint = property === "position" || property === "scale";

  const commit = (
    e: ReactFocusEvent<HTMLInputElement>,
    apply: (value: number) => void,
  ) => {
    const value = Number(e.currentTarget.value);
    if (Number.isFinite(value)) apply(value);
  };
  const onEnter = (e: ReactKeyboardEvent<HTMLInputElement>) => {
    if (e.key === "Enter") e.currentTarget.blur();
  };

  return (
    <div className="kf-editor">
      {keyframes.map((kf, index) => {
        const point = kf.value as Point;
        const scalar = kf.value as number;
        return (
          <div className="kf-edit-row" key={`${property}-${index}-${kf.time}`}>
            <span className="kf-edit-dot">◆</span>
            <input
              className="kf-edit-input kf-time-input"
              type="number"
              min={0}
              step={0.001}
              defaultValue={round(kf.time, 3)}
              title="Time (seconds)"
              disabled={disabled}
              onBlur={e => commit(e, v => {
                if (Math.abs(v - kf.time) > 5e-4) {
                  onUpdate(kf.time, { newTime: Math.max(0, v) });
                }
              })}
              onKeyDown={onEnter}
            />
            {isPoint ? (
              <>
                <input
                  className="kf-edit-input"
                  type="number"
                  step={1}
                  defaultValue={round(point.x, 1)}
                  title="X"
                  disabled={disabled}
                  onBlur={e => commit(e, v => onUpdate(kf.time, { x: v }))}
                  onKeyDown={onEnter}
                />
                <input
                  className="kf-edit-input"
                  type="number"
                  step={1}
                  defaultValue={round(point.y, 1)}
                  title="Y"
                  disabled={disabled}
                  onBlur={e => commit(e, v => onUpdate(kf.time, { y: v }))}
                  onKeyDown={onEnter}
                />
              </>
            ) : (
              <input
                className="kf-edit-input"
                type="number"
                step={0.1}
                min={property === "opacity" ? 0 : undefined}
                max={property === "opacity" ? 100 : undefined}
                defaultValue={round(scalar, 2)}
                title={property === "opacity" ? "Opacity %" : "Rotation degrees"}
                disabled={disabled}
                onBlur={e => commit(e, v => onUpdate(kf.time, { x: v }))}
                onKeyDown={onEnter}
              />
            )}
            <select
              className="kf-easing"
              value={kf.easing}
              title="Outgoing easing"
              disabled={disabled}
              onChange={e => onUpdate(kf.time, { easing: e.target.value })}
            >
              {EASING_OPTIONS.map(option => (
                <option key={option} value={option}>{option}</option>
              ))}
            </select>
            <button
              className="kf-edit-remove"
              title="Remove keyframe"
              disabled={disabled}
              onClick={() => onRemove(kf.time)}
            >
              ×
            </button>
          </div>
        );
      })}
    </div>
  );
}

export default App;
