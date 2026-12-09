// Processing panel: Auto / manual settings, EQ curve, voice analysis.
import type { Params, ProjectView } from "./api";

type Key = keyof Params;

interface Slider {
  key: Key;
  label: string;
  min: number;
  max: number;
  step: number;
  fmt: (v: number) => string;
  help: string;
  advanced?: boolean;
  /** Recomputes files: send on release only. */
  heavy?: boolean;
}

const db = (v: number) => `${v > 0 ? "+" : ""}${v.toFixed(1)} dB`;

export const SECTIONS: { title: string; icon: string; sliders: Slider[] }[] = [
  {
    title: "Nettoyage",
    icon: "🧹",
    sliders: [
      { key: "denoise", label: "Réduction de bruit (IA)", min: 0, max: 1, step: 0.01, fmt: (v) => `${Math.round(v * 100)} %`, help: "Supprime ventilateur, clim, souffle, bruit de rue. 100 % = maximum." },
      { key: "pro_db", label: "IA pro (DeepFilterNet)", min: 0, max: 40, step: 1, fmt: (v) => (v === 0 ? "off" : v >= 40 ? "max" : `-${v} dB`), help: "Réseau de neurones type Discord/Krisp : enlève aussi le bruit SOUS ta voix. Remplace l'IA standard (le curseur du dessus n'agit plus) ; ton empreinte du bruit s'applique en plus. 20-30 dB = naturel, max = le plus propre (peut sonner un peu robotique). Calcul : ~1 min pour 15 min de voix.", heavy: true },
      { key: "declick", label: "Clics de bouche", min: 0, max: 10, step: 1, fmt: (v) => (v === 0 ? "off" : `${v} / 10`), help: "Répare les petits « tc » de salive et de langue, sans toucher aux « t », « k », « p ». Plus haut = en trouve plus (les clics réparés sont marqués en rose).", heavy: true },
      { key: "breath_db", label: "Respirations & bruits entre phrases", min: 0, max: 24, step: 0.5, fmt: (v) => (v === 0 ? "off" : `-${v.toFixed(1)} dB`), help: "Baisse les respirations et le bruit de la pièce entre les phrases, sans les couper net." },
      { key: "gate_rel_db", label: "Seuil respirations", min: -50, max: -15, step: 0.5, fmt: (v) => `${v.toFixed(1)} dB`, help: "Plus haut = baisse aussi les sons faibles. Relatif au niveau de ta voix.", advanced: true },
      { key: "hpf_hz", label: "Coupe-bas", min: 40, max: 200, step: 1, fmt: (v) => `${Math.round(v)} Hz`, help: "Retire les grondements, les chocs sur le bureau et les « pops »." },
    ],
  },
  {
    title: "Égaliseur",
    icon: "🎚️",
    sliders: [
      { key: "eq_low", label: "Graves · 110 Hz", min: -12, max: 12, step: 0.5, fmt: db, help: "Chaleur / corps de la voix. Trop = voix boomy." },
      { key: "eq_mud", label: "Boue · 300 Hz", min: -12, max: 12, step: 0.5, fmt: db, help: "Baisser rend la voix plus claire, moins « dans une pièce »." },
      { key: "eq_box", label: "Carton · 800 Hz", min: -12, max: 12, step: 0.5, fmt: db, help: "Baisser enlève l'effet « voix dans une boîte » / nasal." },
      { key: "eq_presence", label: "Présence · 4 kHz", min: -12, max: 12, step: 0.5, fmt: db, help: "Intelligibilité, la voix passe devant. Trop = agressif." },
      { key: "eq_air", label: "Air · 10 kHz", min: -12, max: 12, step: 0.5, fmt: db, help: "Brillance, effet « micro de studio »." },
    ],
  },
  {
    title: "Dynamique",
    icon: "📈",
    sliders: [
      { key: "comp_ratio", label: "Compression", min: 1, max: 8, step: 0.1, fmt: (v) => (v <= 1.01 ? "off" : `${v.toFixed(1)} : 1`), help: "Égalise le volume : les passages forts et faibles se rapprochent." },
      { key: "comp_rel_db", label: "Seuil compression", min: -20, max: 6, step: 0.5, fmt: db, help: "Plus bas = compresse plus souvent. Relatif au niveau de ta voix.", advanced: true },
      { key: "peak_rel_db", label: "Contrôle des pics", min: 0, max: 18, step: 0.5, fmt: (v) => `+${v.toFixed(1)} dB`, help: "Écrase les pics brusques (rires, plosives). Plus bas = plus fort.", advanced: true },
      { key: "deess_db", label: "De-esser (sifflantes)", min: 0, max: 12, step: 0.5, fmt: (v) => (v === 0 ? "off" : `-${v.toFixed(1)} dB max`), help: "Adoucit les « s », « ch », « z » qui sifflent." },
      { key: "deess_rel_db", label: "Seuil de-esser", min: -12, max: 12, step: 0.5, fmt: db, help: "Plus bas = agit sur plus de sifflantes.", advanced: true },
    ],
  },
];

export const TARGETS = [
  { v: -14, label: "YouTube / Spotify (-14 LUFS)" },
  { v: -11, label: "Réseaux sociaux, plus fort (-11 LUFS)" },
  { v: -16, label: "Podcast Apple (-16 LUFS)" },
  { v: -18, label: "Doux / ASMR (-18 LUFS)" },
  { v: -23, label: "Télé / broadcast (-23 LUFS)" },
];

// ---- EQ curve (same RBJ formulas as the engine) ---------------------------

function biquadMag(type: "hp" | "ls" | "pk" | "hs", f0: number, q: number, gain: number, f: number, fs = 48000) {
  const w0 = (2 * Math.PI * f0) / fs;
  const cw = Math.cos(w0);
  const sw = Math.sin(w0);
  const A = Math.pow(10, gain / 40);
  let b0 = 1, b1 = 0, b2 = 0, a0 = 1, a1 = 0, a2 = 0;
  if (type === "hp") {
    const al = sw / (2 * q);
    [b0, b1, b2, a0, a1, a2] = [(1 + cw) / 2, -(1 + cw), (1 + cw) / 2, 1 + al, -2 * cw, 1 - al];
  } else if (type === "pk") {
    const al = sw / (2 * q);
    [b0, b1, b2, a0, a1, a2] = [1 + al * A, -2 * cw, 1 - al * A, 1 + al / A, -2 * cw, 1 - al / A];
  } else {
    const al = (sw / 2) * Math.SQRT2;
    const sa = 2 * Math.sqrt(A) * al;
    if (type === "ls") {
      [b0, b1, b2, a0, a1, a2] = [A * (A + 1 - (A - 1) * cw + sa), 2 * A * (A - 1 - (A + 1) * cw), A * (A + 1 - (A - 1) * cw - sa), A + 1 + (A - 1) * cw + sa, -2 * (A - 1 + (A + 1) * cw), A + 1 + (A - 1) * cw - sa];
    } else {
      [b0, b1, b2, a0, a1, a2] = [A * (A + 1 + (A - 1) * cw + sa), -2 * A * (A - 1 + (A + 1) * cw), A * (A + 1 + (A - 1) * cw - sa), A + 1 - (A - 1) * cw + sa, 2 * (A - 1 - (A + 1) * cw), A + 1 - (A - 1) * cw - sa];
    }
  }
  const w = (2 * Math.PI * f) / fs;
  const re = (c0: number, c1: number, c2: number) => c0 + c1 * Math.cos(w) + c2 * Math.cos(2 * w);
  const im = (c1: number, c2: number) => -(c1 * Math.sin(w) + c2 * Math.sin(2 * w));
  const num = Math.hypot(re(b0, b1, b2), im(b1, b2));
  const den = Math.hypot(re(a0, a1, a2), im(a1, a2));
  return 20 * Math.log10(num / den);
}

export function drawEq(c: HTMLCanvasElement, p: Params) {
  const r = c.getBoundingClientRect();
  const dpr = window.devicePixelRatio || 1;
  c.width = Math.round(r.width * dpr);
  c.height = Math.round(r.height * dpr);
  const g = c.getContext("2d")!;
  const W = c.width;
  const H = c.height;
  g.fillStyle = "#111318";
  g.fillRect(0, 0, W, H);
  const fx = (f: number) => (Math.log10(f / 20) / Math.log10(20000 / 20)) * W;
  const range = 15;
  const fy = (d: number) => H / 2 - (d / range) * (H / 2 - 4 * dpr);
  g.strokeStyle = "#20242c";
  g.font = `${9 * dpr}px ui-monospace, monospace`;
  g.fillStyle = "#596070";
  for (const f of [50, 100, 200, 500, 1000, 2000, 5000, 10000]) {
    g.beginPath();
    g.moveTo(fx(f), 0);
    g.lineTo(fx(f), H);
    g.stroke();
    g.fillText(f >= 1000 ? `${f / 1000}k` : `${f}`, fx(f) + 2 * dpr, H - 3 * dpr);
  }
  for (const d of [-12, -6, 0, 6, 12]) {
    g.strokeStyle = d === 0 ? "#2f3541" : "#1b1f26";
    g.beginPath();
    g.moveTo(0, fy(d));
    g.lineTo(W, fy(d));
    g.stroke();
  }
  const resp = (f: number) =>
    biquadMag("hp", p.hpf_hz, 0.5412, 0, f) +
    biquadMag("hp", p.hpf_hz, 1.3066, 0, f) +
    biquadMag("ls", 110, 0, p.eq_low, f) +
    biquadMag("pk", 300, 1.0, p.eq_mud, f) +
    biquadMag("pk", 800, 1.2, p.eq_box, f) +
    biquadMag("pk", 4000, 0.9, p.eq_presence, f) +
    biquadMag("hs", 10000, 0, p.eq_air, f);
  g.beginPath();
  for (let x = 0; x <= W; x += 2) {
    const f = 20 * Math.pow(1000, x / W);
    const y = fy(Math.max(-range, Math.min(range, resp(f))));
    x === 0 ? g.moveTo(x, y) : g.lineTo(x, y);
  }
  g.strokeStyle = "#ff8a3d";
  g.lineWidth = 2 * dpr;
  g.stroke();
  g.lineTo(W, H);
  g.lineTo(0, H);
  g.closePath();
  g.fillStyle = "rgba(255,138,61,0.08)";
  g.fill();
  g.lineWidth = 1;
}

// ---- Analysis summary -------------------------------------------------------

export function analysisRows(p: ProjectView): { label: string; value: string; tone: "good" | "ok" | "bad" | "" ; hint: string }[] {
  const a = p.report.analysis;
  if (p.len === 0 || p.report.speech_seconds < 1) return [];
  const snr = a.speech_db - a.noise_db;
  const snrTone = snr >= 50 ? "good" : snr >= 35 ? "ok" : "bad";
  const snrWord = snr >= 50 ? "excellent" : snr >= 40 ? "bon" : snr >= 30 ? "moyen" : "bruyant";
  const lvlTone = a.speech_db > -30 && a.speech_db < -12 ? "good" : a.speech_db > -40 ? "ok" : "bad";
  const peakTone = a.peak_db > -0.5 ? "bad" : a.peak_db > -3 ? "ok" : "good";
  return [
    { label: "Niveau de la voix", value: `${a.speech_db.toFixed(1)} dBFS`, tone: lvlTone, hint: lvlTone === "bad" ? "Trop faible : monte le gain de ta carte son." : "Idéal entre -30 et -12 dBFS." },
    { label: "Bruit de fond", value: `${a.noise_db.toFixed(1)} dBFS`, tone: snrTone, hint: `Après IA : ${a.clean_noise_db.toFixed(0)} dBFS` },
    { label: "Voix / bruit", value: `${snr.toFixed(0)} dB · ${snrWord}`, tone: snrTone, hint: "Au-dessus de 40 dB, c'est une prise propre." },
    { label: "Pic maximum", value: `${a.peak_db.toFixed(1)} dBFS`, tone: peakTone, hint: peakTone === "bad" ? "Saturation détectée : baisse un peu le gain." : "Pas de saturation." },
    { label: "Hauteur de la voix", value: a.f0_hz > 0 ? `${Math.round(a.f0_hz)} Hz` : "—", tone: "", hint: "Utilisée pour régler le coupe-bas." },
    { label: "Volume final", value: p.loudness_valid ? `${p.lufs.toFixed(1)} LUFS` : "calcul…", tone: p.loudness_valid ? (Math.abs(p.lufs - p.params.target_lufs) < 0.6 ? "good" : "ok") : "", hint: `Cible ${p.params.target_lufs} LUFS · gain ${p.gain_db >= 0 ? "+" : ""}${p.gain_db.toFixed(1)} dB` },
  ];
}
