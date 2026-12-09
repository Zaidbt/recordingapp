// Bridge to the Rust backend (Tauri). In a plain browser (UI development),
// a mock backend is used instead so the interface can be previewed.
import { invoke } from "@tauri-apps/api/core";
import { open, save } from "@tauri-apps/plugin-dialog";
import { mockInvoke } from "./mock";

export const isTauri = "__TAURI_INTERNALS__" in window;

export function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  return isTauri ? invoke<T>(cmd, args) : mockInvoke<T>(cmd, args);
}

export async function pickAudioFile(): Promise<string | null> {
  if (!isTauri) return "/demo/voix.mp3";
  const r = await open({
    multiple: false,
    filters: [{ name: "Audio", extensions: ["wav", "mp3", "m4a", "aac", "flac", "ogg", "f32"] }],
  });
  return typeof r === "string" ? r : null;
}

export async function pickFolder(): Promise<string | null> {
  if (!isTauri) return null;
  const r = await open({ directory: true, multiple: false });
  return typeof r === "string" ? r : null;
}

export async function pickSavePath(defaultPath: string): Promise<string | null> {
  if (!isTauri) return defaultPath;
  return await save({ defaultPath, filters: [{ name: "WAV", extensions: ["wav"] }] });
}

export interface Params {
  hpf_hz: number;
  denoise: number;
  nr_db: number;
  nr_sens: number;
  declick: number;
  pro_db: number;
  breath_db: number;
  gate_rel_db: number;
  eq_low: number;
  eq_mud: number;
  eq_box: number;
  eq_presence: number;
  eq_air: number;
  deess_db: number;
  deess_rel_db: number;
  comp_rel_db: number;
  comp_ratio: number;
  peak_rel_db: number;
  target_lufs: number;
  ceiling_db: number;
}

export interface Analysis {
  speech_db: number;
  noise_db: number;
  clean_noise_db: number;
  sib_db: number;
  f0_hz: number;
  peak_db: number;
}

export interface Report {
  analysis: Analysis;
  bands: number[];
  dynamics_db: number;
  speech_seconds: number;
}

export interface ProjectView {
  name: string;
  path: string;
  len: number;
  sample_rate: number;
  edit_points: number[];
  params: Params;
  report: Report;
  gain_db: number;
  lufs: number;
  loudness_valid: boolean;
  auto_enabled: boolean;
  can_undo: boolean;
  can_redo: boolean;
  revision: number;
  noise: NoiseInfo | null;
  gain_regions: [number, number, number][];
  music: MusicView | null;
  /** Repaired mouth clicks (timeline positions). */
  clicks: number[];
}

export interface MusicView {
  name: string;
  seconds: number;
  volume_db: number;
  duck_db: number;
  looped: boolean;
}

export interface NoiseInfo {
  seconds: number;
  manual: boolean;
  applied: boolean;
}

export interface NoiseView {
  freqs: number[];
  mean_db: number[];
  peak_db: number[];
  seconds: number;
  manual: boolean;
  nr_db: number;
  sens: number;
  applied: boolean;
  locked: boolean;
}

export interface Job {
  label: string;
  progress: number;
}

export interface Poll {
  revision: number;
  levels: number[];
  clipped: boolean;
  input_error: string | null;
  recording: boolean;
  rec_seconds: number;
  live_peaks: number[];
  playing: boolean;
  play_pos: number;
  job: Job | null;
  message: string | null;
}

export interface InputDevice {
  name: string;
  channels: number;
  sample_rate: number;
  is_default: boolean;
}

export interface ProjectEntry {
  name: string;
  path: string;
  seconds: number;
  modified: number;
}

export interface Home {
  projects_dir: string;
  projects: ProjectEntry[];
}
