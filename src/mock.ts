// Fake backend used only when the UI runs in a normal browser (npm run dev),
// so the interface can be designed and tested without the desktop app.
import type { Home, InputDevice, Params, Poll, ProjectView } from "./api";

const SR = 48000;
let revision = 1;
let len = SR * 60 * 12.5;
let playing = false;
let playStart = 0;
let playFrom = 0;
let recording = false;
let recStart = 0;
let livePeaks: number[] = [];
let message: string | null = null;
let undo: number[] = [];
let redo: number[] = [];
let gains: [number, number, number][] = [];
let noise: { seconds: number; manual: boolean; applied: boolean } | null = { seconds: 9.4, manual: false, applied: true };

const params: Params = {
  hpf_hz: 85,
  denoise: 0.82,
  nr_db: 14,
  nr_sens: 6,
  declick: 5,
  pro_db: 0,
  breath_db: 8,
  gate_rel_db: -32,
  eq_low: -1,
  eq_mud: -2.5,
  eq_box: -1.5,
  eq_presence: 2.5,
  eq_air: 2,
  deess_db: 5,
  deess_rel_db: -2,
  comp_rel_db: -3,
  comp_ratio: 3,
  peak_rel_db: 9,
  target_lufs: -14,
  ceiling_db: -1,
};

function voice(t: number): number {
  // Phrases of ~4-9 s separated by pauses, syllable envelope inside.
  const phrase = Math.sin(t * 0.37) + Math.sin(t * 0.91 + 1) * 0.6 > -0.45;
  if (!phrase) return 0.004 + 0.002 * Math.random();
  const syl = Math.abs(Math.sin(t * 9.1)) * (0.5 + 0.5 * Math.abs(Math.sin(t * 1.7)));
  return 0.05 + 0.5 * syl * (0.7 + 0.3 * Math.random());
}

function project(): ProjectView {
  return {
    name: "Le pêcheur et la boîte — épisode 3",
    path: "C:/Users/Moi/Documents/Vox Studio/Le pêcheur",
    len,
    sample_rate: SR,
    edit_points: [0, SR * 95, SR * 260, SR * 431, len],
    params: { ...params },
    report: {
      analysis: { speech_db: -24.3, noise_db: -68.2, clean_noise_db: -84.0, sib_db: -41.5, f0_hz: 118, peak_db: -4.1 },
      bands: [-3.1, 0, -1.2, -9.4, -18.0],
      dynamics_db: 14.2,
      speech_seconds: 600,
    },
    gain_db: 9.6,
    lufs: params.target_lufs + 0.03,
    loudness_valid: true,
    auto_enabled: true,
    can_undo: undo.length > 0,
    can_redo: redo.length > 0,
    revision,
    noise,
    gain_regions: gains,
    music,
    clicks: params.declick > 0 ? Array.from({ length: 40 }, (_, i) => Math.round((i * 17.3 + 3) * SR) % len) : [],
  };
}

let music: { name: string; seconds: number; volume_db: number; duck_db: number; looped: boolean } | null = null;

export async function mockInvoke<T>(cmd: string, args: Record<string, unknown> = {}): Promise<T> {
  const a = args as any;
  const r = ((): unknown => {
    switch (cmd) {
      case "home":
        return {
          projects_dir: "C:/Users/Moi/Documents/Vox Studio",
          projects: [
            { name: "Le pêcheur et la boîte — épisode 3", path: "p1", seconds: 750, modified: Date.now() / 1000 - 3600 },
            { name: "Documentaire — les abysses", path: "p2", seconds: 1032, modified: Date.now() / 1000 - 86400 * 2 },
            { name: "Short — pourquoi le ciel est bleu", path: "p3", seconds: 41, modified: Date.now() / 1000 - 86400 * 5 },
          ],
        } satisfies Home;
      case "create_project":
      case "open_project":
      case "get_project":
        return project();
      case "close_project":
        return null;
      case "peaks": {
        const out: number[] = [];
        const { start, end, columns } = a;
        for (let i = 0; i < columns; i++) {
          const t = (start + ((end - start) * (i + 0.5)) / columns) / SR;
          const v = voice(t);
          out.push(-v * (0.8 + 0.2 * Math.random()), v);
        }
        return out;
      }
      case "list_inputs":
        return [
          { name: "Analogue 1 + 2 (MiniFuse 2)", channels: 2, sample_rate: 48000, is_default: true },
          { name: "Microphone (Realtek High Definition Audio)", channels: 2, sample_rate: 48000, is_default: false },
        ] satisfies InputDevice[];
      case "select_input":
        return { name: a.name, channels: 2, sample_rate: 48000 };
      case "record_start":
        recording = true;
        recStart = performance.now();
        livePeaks = [];
        return null;
      case "record_stop":
        recording = false;
        len += ((performance.now() - recStart) / 1000) * SR;
        revision++;
        message = "Prise ajoutée, nettoyée et analysée.";
        return null;
      case "poll": {
        const now = performance.now();
        if (recording) {
          const target = Math.floor((now - recStart) / 10);
          while (livePeaks.length / 2 < target) {
            const v = voice(livePeaks.length / 200) * 0.6;
            livePeaks.push(-v, v);
          }
        }
        const lvl = recording || true ? -18 - 14 * Math.random() : -90;
        const pos = playing ? playFrom + ((now - playStart) / 1000) * SR : 0;
        if (playing && pos >= len) playing = false;
        const m = message;
        message = null;
        return {
          revision,
          levels: [lvl, -62 - 3 * Math.random()],
          clipped: false,
          input_error: null,
          recording,
          rec_seconds: recording ? (now - recStart) / 1000 : 0,
          live_peaks: livePeaks.slice(a.liveFrom * 2),
          playing,
          play_pos: Math.floor(pos),
          job: null,
          message: m,
        } satisfies Poll;
      }
      case "play":
        playing = true;
        playStart = performance.now();
        playFrom = a.from ?? 0;
        return null;
      case "stop": {
        const pos = playFrom + ((performance.now() - playStart) / 1000) * SR;
        playing = false;
        return Math.floor(pos);
      }
      case "set_bypass":
        return null;
      case "set_params":
        Object.assign(params, a.params);
        revision++;
        return null;
      case "noise_view": {
        if (!noise) return null as T;
        const freqs = Array.from({ length: 160 }, (_, i) => 40 * Math.pow(500, i / 159));
        const mean = freqs.map((f) => -95 + 12 * Math.exp(-Math.pow(Math.log(f / 120), 2)) - 6 * Math.log10(f / 40) + (Math.abs(f - 50) < 8 ? 15 : 0));
        return { freqs, mean_db: mean, peak_db: mean.map((d) => d + 6), seconds: noise.seconds, manual: noise.manual, nr_db: params.nr_db, sens: params.nr_sens, applied: noise.applied, locked: true } as T;
      }
      case "noise_preview":
        playing = true;
        playStart = performance.now();
        playFrom = 0;
        return null as T;
      case "apply_noise":
        params.nr_db = a.nrDb;
        params.nr_sens = a.sens;
        if (noise) noise.applied = true;
        message = "Bruit de fond retiré sur tout l'audio ✔";
        revision++;
        return null as T;
      case "get_script":
        return (localStorage.getItem("mockScript") ?? "Il était une fois, dans un petit port de pêche, un vieil homme qui ne parlait jamais.\n\nChaque matin, il partait avant l'aube, seul sur sa barque, et revenait le soir sans un seul poisson. Les gens du village se moquaient de lui.\n\nMais un jour, il rapporta une boîte en bois, fermée par une serrure rouillée…") as T;
      case "set_script":
        localStorage.setItem("mockScript", a.text);
        return null as T;
      case "repair_click":
        message = "1 clic(s) réparé(s).";
        revision++;
        return null as T;
      case "apply_effect":
        gains.push([a.start, a.end, 0.5]);
        message = `Effet « ${a.label} » appliqué.`;
        revision++;
        return null as T;
      case "toggle_mute":
        gains.push([a.start, a.end, 0]);
        revision++;
        return "Sélection rendue muette" as T;
      case "find_breaths": {
        const g = a.reduceDb >= 60 ? 0 : Math.pow(10, -a.reduceDb / 20);
        for (let t = 7; t < len / SR; t += 9) gains.push([t * SR, (t + 0.4) * SR, g]);
        message = `${gains.length} respirations baissées`;
        revision++;
        return null as T;
      }
      case "learn_noise":
        noise = { seconds: a.start == null ? 9.4 : (a.end - a.start) / SR, manual: a.start != null, applied: true };
        if (params.nr_db === 0) params.nr_db = 14;
        revision++;
        return (a.start == null ? "Bruit appris automatiquement sur les pauses." : "Bruit appris sur ta sélection.") as T;
      case "apply_nr":
        if (noise) noise.applied = true;
        revision++;
        return null as T;
      case "run_auto":
        message = "Réglages automatiques appliqués.";
        revision++;
        return null;
      case "delete_range":
        undo.push(len);
        redo = [];
        len -= a.end - a.start;
        revision++;
        return `${((a.end - a.start) / SR).toFixed(2)} s supprimées`;
      case "crop":
        undo.push(len);
        len = a.end - a.start;
        revision++;
        return "Seule la sélection est conservée";
      case "undo":
        if (undo.length) {
          redo.push(len);
          len = undo.pop()!;
          revision++;
        }
        return "Annulé";
      case "redo":
        if (redo.length) {
          undo.push(len);
          len = redo.pop()!;
          revision++;
        }
        return "Rétabli";
      case "preview_silences": {
        const out: number[] = [];
        for (let t = 0; t < len / SR; t += 0.05) {
          if (voice(t) < 0.01) {
            const s = t;
            while (t < len / SR && voice(t) < 0.01) t += 0.05;
            if (t - s >= a.maxS) out.push(Math.floor(s * SR), Math.floor(t * SR));
          }
        }
        return out;
      }
      case "shorten_silences":
        undo.push(len);
        len -= SR * 41.3;
        revision++;
        return "37 pauses raccourcies, 41.3 s gagnées";
      case "import_music":
        music = { name: "lofi_chill.mp3", seconds: 142, volume_db: -12, duck_db: 8, looped: true };
        message = "Musique ajoutée : lofi_chill.mp3 🎵";
        revision++;
        return null;
      case "set_music_mix":
        if (music) music = { ...music, volume_db: a.volumeDb, duck_db: a.duckDb, looped: a.looped };
        revision++;
        return null;
      case "remove_music":
        music = null;
        revision++;
        return null;
      case "import_audio":
        message = "Fichier importé.";
        revision++;
        return null;
      case "default_export_path":
        return "C:/Users/Moi/Documents/Vox Studio/Le pêcheur/exports/Le pêcheur.wav";
      case "export":
        message = "Exporté : C:/Users/Moi/Documents/Vox Studio/Le pêcheur/exports/Le pêcheur.wav";
        return null;
      case "reveal":
        return null;
    }
    throw new Error("mock: unknown command " + cmd);
  })();
  return r as T;
}
