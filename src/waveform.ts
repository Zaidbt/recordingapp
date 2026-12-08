// Waveform view: overview strip (whole project) + zoomable main view.
// Click = place cursor, drag = select, wheel = zoom, Shift+wheel = scroll.
import { call } from "./api";

const SR = 48000;

export function fmtTime(samples: number, decimals = 1): string {
  const s = Math.max(0, samples / SR);
  const m = Math.floor(s / 60);
  const sec = s - m * 60;
  const secStr = sec.toFixed(decimals).padStart(decimals ? 3 + decimals : 2, "0");
  return `${m}:${secStr}`;
}

interface PeakCache {
  start: number;
  end: number;
  cols: number;
  data: number[];
}

export class Waveform {
  len = 0;
  start = 0;
  end = SR * 10;
  cursor = 0;
  sel: { a: number; b: number } | null = null;
  playPos: number | null = null;
  editPoints: number[] = [];
  silences: number[] | null = null;
  /** Ranges with lowered volume: [start, end, gain] (0 = muted). */
  gains: [number, number, number][] = [];
  /** Repaired mouth clicks (timeline positions). */
  clicks: number[] = [];
  live: { peaks: number[]; seconds: number } | null = null;
  onChange: () => void = () => {};

  private main: HTMLCanvasElement;
  private over: HTMLCanvasElement;
  private peaks: PeakCache | null = null;
  private overview: PeakCache | null = null;
  private seq = 0;
  private dirty = true;
  private fetchTimer = 0;
  private drag: { x0: number; s0: number; moved: boolean } | null = null;
  private overDrag = false;

  constructor(main: HTMLCanvasElement, over: HTMLCanvasElement) {
    this.main = main;
    this.over = over;
    new ResizeObserver(() => {
      this.fit();
      this.refresh();
    }).observe(main.parentElement!);
    main.addEventListener("mousedown", (e) => this.down(e));
    window.addEventListener("mousemove", (e) => this.move(e));
    window.addEventListener("mouseup", () => this.up());
    main.addEventListener("wheel", (e) => this.wheel(e), { passive: false });
    over.addEventListener("mousedown", (e) => {
      this.overDrag = true;
      this.overJump(e);
    });
    window.addEventListener("mousemove", (e) => this.overDrag && this.overJump(e));
    window.addEventListener("mouseup", () => (this.overDrag = false));
    const loop = () => {
      if (this.dirty) {
        this.dirty = false;
        this.draw();
      }
      requestAnimationFrame(loop);
    };
    requestAnimationFrame(loop);
  }

  private fit() {
    for (const c of [this.main, this.over]) {
      const r = c.getBoundingClientRect();
      const dpr = window.devicePixelRatio || 1;
      c.width = Math.max(1, Math.round(r.width * dpr));
      c.height = Math.max(1, Math.round(r.height * dpr));
    }
    this.dirty = true;
  }

  setLength(len: number, editPoints: number[]) {
    const wasAll = this.start <= 0 && this.end >= this.len;
    this.len = len;
    this.editPoints = editPoints;
    if (wasAll || this.end > len || this.len === 0) {
      this.start = 0;
      this.end = Math.max(len, SR * 5);
    }
    this.cursor = Math.min(this.cursor, len);
    if (this.sel && this.sel.b > len) this.sel = null;
    this.peaks = null;
    this.overview = null;
    this.refresh();
  }

  invalidate() {
    this.dirty = true;
  }

  /** Re-fetch peaks for the current view (debounced). */
  refresh() {
    this.dirty = true;
    clearTimeout(this.fetchTimer);
    this.fetchTimer = window.setTimeout(() => this.fetch(), 16);
  }

  private async fetch() {
    if (this.len === 0) {
      this.peaks = null;
      this.overview = null;
      this.dirty = true;
      return;
    }
    const seq = ++this.seq;
    const cols = Math.max(1, Math.floor(this.main.width / (window.devicePixelRatio > 1 ? 2 : 1)));
    const [start, end] = [Math.floor(this.start), Math.ceil(this.end)];
    const data = await call<number[]>("peaks", { start, end, columns: cols });
    if (seq === this.seq) {
      this.peaks = { start, end, cols, data };
      this.dirty = true;
    }
    if (!this.overview) {
      const oc = Math.max(1, this.over.width);
      const od = await call<number[]>("peaks", { start: 0, end: this.len, columns: oc });
      this.overview = { start: 0, end: this.len, cols: oc, data: od };
      this.dirty = true;
    }
  }

  span() {
    return this.end - this.start;
  }

  private xToS(clientX: number): number {
    const r = this.main.getBoundingClientRect();
    const f = (clientX - r.left) / r.width;
    return Math.round(Math.max(0, Math.min(this.len, this.start + f * this.span())));
  }

  setView(start: number, end: number) {
    const minSpan = SR * 0.05;
    const maxSpan = Math.max(this.len, SR * 5);
    let span = Math.min(maxSpan, Math.max(minSpan, end - start));
    start = Math.max(0, Math.min(start, maxSpan - span));
    this.start = start;
    this.end = start + span;
    this.refresh();
    this.onChange();
  }

  zoom(factor: number, around?: number) {
    const c = around ?? (this.playPos ?? this.cursor);
    const f = (c - this.start) / this.span();
    const span = this.span() * factor;
    this.setView(c - f * span, c - f * span + span);
  }

  showAll() {
    this.setView(0, Math.max(this.len, SR * 5));
  }

  /** Keep the playhead visible while playing. */
  follow(pos: number) {
    if (pos > this.end - this.span() * 0.05 || pos < this.start) {
      this.setView(pos - this.span() * 0.1, pos + this.span() * 0.9);
    }
  }

  private down(e: MouseEvent) {
    if (e.button !== 0 || this.live) return;
    const s = this.xToS(e.clientX);
    if (e.shiftKey) {
      const a = this.sel ? this.sel.a : this.cursor;
      this.sel = { a: Math.min(a, s), b: Math.max(a, s) };
      this.dirty = true;
      this.onChange();
      return;
    }
    this.drag = { x0: e.clientX, s0: s, moved: false };
  }

  private move(e: MouseEvent) {
    if (!this.drag) return;
    if (Math.abs(e.clientX - this.drag.x0) > 3) this.drag.moved = true;
    if (this.drag.moved) {
      const s = this.xToS(e.clientX);
      this.sel = { a: Math.min(s, this.drag.s0), b: Math.max(s, this.drag.s0) };
      this.cursor = this.sel.a;
      this.dirty = true;
      this.onChange();
    }
  }

  private up() {
    if (!this.drag) return;
    if (!this.drag.moved) {
      this.cursor = this.drag.s0;
      this.sel = null;
    }
    this.drag = null;
    this.dirty = true;
    this.onChange();
  }

  private wheel(e: WheelEvent) {
    e.preventDefault();
    if (e.shiftKey || Math.abs(e.deltaX) > Math.abs(e.deltaY)) {
      const d = (e.shiftKey ? e.deltaY : e.deltaX) / 800;
      this.setView(this.start + d * this.span(), this.end + d * this.span());
    } else {
      this.zoom(Math.pow(1.0018, e.deltaY), this.xToS(e.clientX));
    }
  }

  private overJump(e: MouseEvent) {
    const r = this.over.getBoundingClientRect();
    const f = Math.max(0, Math.min(1, (e.clientX - r.left) / r.width));
    const c = f * Math.max(this.len, SR * 5);
    this.setView(c - this.span() / 2, c + this.span() / 2);
  }

  /** Display gain so quiet recordings still fill the view (max x8). */
  private vscale(): number {
    const o = this.overview;
    if (!o) return 1;
    let m = 0;
    for (const v of o.data) m = Math.max(m, Math.abs(v));
    return m > 0 ? Math.min(8, 0.92 / m) : 1;
  }

  private draw() {
    this.drawOverview();
    if (this.live) return this.drawLive();
    const c = this.main;
    const g = c.getContext("2d")!;
    const W = c.width;
    const H = c.height;
    const dpr = window.devicePixelRatio || 1;
    const ruler = 22 * dpr;
    const mid = ruler + (H - ruler) / 2;
    const amp = ((H - ruler) / 2 - 6 * dpr) * this.vscale();
    const sx = (s: number) => ((s - this.start) / this.span()) * W;
    g.clearRect(0, 0, W, H);
    g.fillStyle = "#111318";
    g.fillRect(0, 0, W, H);

    // Ruler + grid
    const steps = [0.05, 0.1, 0.2, 0.5, 1, 2, 5, 10, 15, 30, 60, 120, 300, 600];
    const spanS = this.span() / SR;
    const step = steps.find((s) => (s / spanS) * W >= 90 * dpr) ?? 1200;
    g.fillStyle = "#181b22";
    g.fillRect(0, 0, W, ruler);
    g.font = `${11 * dpr}px ui-monospace, Consolas, monospace`;
    g.textBaseline = "middle";
    for (let t = Math.floor(this.start / SR / step) * step; t * SR <= this.end; t += step) {
      const x = Math.round(sx(t * SR)) + 0.5;
      g.strokeStyle = "#232731";
      g.beginPath();
      g.moveTo(x, ruler);
      g.lineTo(x, H);
      g.stroke();
      g.strokeStyle = "#4a5060";
      g.beginPath();
      g.moveTo(x, ruler - 7 * dpr);
      g.lineTo(x, ruler);
      g.stroke();
      g.fillStyle = "#8a90a0";
      g.fillText(fmtTime(t * SR, step < 1 ? 2 : 0), x + 4 * dpr, ruler / 2);
    }
    g.strokeStyle = "#232731";
    g.beginPath();
    g.moveTo(0, mid + 0.5);
    g.lineTo(W, mid + 0.5);
    g.stroke();

    // Silences that would be shortened
    if (this.silences) {
      for (let i = 0; i < this.silences.length; i += 2) {
        const x0 = sx(this.silences[i]);
        const x1 = sx(this.silences[i + 1]);
        if (x1 < 0 || x0 > W) continue;
        g.fillStyle = "rgba(255, 70, 90, 0.16)";
        g.fillRect(x0, ruler, x1 - x0, H - ruler);
        g.fillStyle = "rgba(255, 70, 90, 0.7)";
        g.fillRect(x0, H - 4 * dpr, x1 - x0, 4 * dpr);
      }
    }

    // Selection
    if (this.sel) {
      const x0 = sx(this.sel.a);
      const x1 = sx(this.sel.b);
      g.fillStyle = "rgba(255, 138, 61, 0.17)";
      g.fillRect(x0, ruler, x1 - x0, H - ruler);
      g.fillStyle = "rgba(255, 138, 61, 0.55)";
      g.fillRect(x0, 0, x1 - x0, ruler);
    }

    // Waveform
    if (this.peaks && this.len > 0) {
      const p = this.peaks;
      const grad = g.createLinearGradient(0, mid - amp, 0, mid + amp);
      grad.addColorStop(0, "#7ef0d9");
      grad.addColorStop(0.5, "#3fc9b0");
      grad.addColorStop(1, "#7ef0d9");
      g.fillStyle = grad;
      const pxPerCol = ((p.end - p.start) / this.span()) * (W / p.cols);
      const x0 = sx(p.start);
      for (let i = 0; i < p.cols; i++) {
        const lo = p.data[2 * i];
        const hi = p.data[2 * i + 1];
        const x = x0 + i * pxPerCol;
        if (x < -pxPerCol || x > W) continue;
        const y0 = Math.max(ruler, mid - hi * amp);
        const y1 = Math.min(H, mid - lo * amp);
        g.fillRect(x, y0, Math.max(1, pxPerCol), Math.max(1, y1 - y0));
      }
    }
    // Muted / turned-down ranges: waveform greyed out, bar + icon at the bottom.
    for (const [a, b, gn] of this.gains) {
      const x0 = sx(a);
      const x1 = sx(b);
      if (x1 < 0 || x0 > W) continue;
      g.fillStyle = gn === 0 ? "rgba(17,19,25,0.78)" : "rgba(17,19,25,0.55)";
      g.fillRect(x0, ruler, x1 - x0, H - ruler);
      g.fillStyle = gn === 0 ? "rgba(160,170,190,0.85)" : "rgba(120,160,255,0.75)";
      g.fillRect(x0, H - 4 * dpr, Math.max(1, x1 - x0), 4 * dpr);
      if (x1 - x0 > 22 * dpr) {
        g.font = `${12 * dpr}px system-ui, sans-serif`;
        g.textAlign = "center";
        g.fillText(gn === 0 ? "🔇" : "🔉", (x0 + x1) / 2, H - 12 * dpr);
        g.textAlign = "left";
      }
    }
    // Repaired mouth clicks: small pink ticks at the top of the waveform.
    if (this.clicks.length) {
      g.fillStyle = "rgba(255,120,170,0.9)";
      let last = -10;
      for (const c of this.clicks) {
        const x = Math.round(sx(c));
        if (x < 0 || x > W || x - last < 3 * dpr) continue;
        last = x;
        g.fillRect(x - dpr, ruler + 2 * dpr, 2 * dpr, 7 * dpr);
      }
    }
    if (this.len === 0) {
      g.fillStyle = "#596070";
      g.font = `${15 * dpr}px system-ui, sans-serif`;
      g.textAlign = "center";
      g.fillText("Appuie sur ● Enregistrer (touche R) ou importe un fichier audio", W / 2, mid);
      g.textAlign = "left";
    }

    // Edit points (cuts)
    g.strokeStyle = "rgba(255,255,255,0.22)";
    g.setLineDash([4 * dpr, 4 * dpr]);
    for (const e of this.editPoints.slice(1, -1)) {
      const x = Math.round(sx(e)) + 0.5;
      if (x < 0 || x > W) continue;
      g.beginPath();
      g.moveTo(x, ruler);
      g.lineTo(x, H);
      g.stroke();
    }
    g.setLineDash([]);

    // End of project
    const xe = sx(this.len);
    if (xe < W) {
      g.fillStyle = "rgba(0,0,0,0.35)";
      g.fillRect(xe, ruler, W - xe, H - ruler);
    }

    // Cursor
    const xc = Math.round(sx(this.cursor)) + 0.5;
    g.strokeStyle = "#e6e8ee";
    g.lineWidth = 1 * dpr;
    g.beginPath();
    g.moveTo(xc, 0);
    g.lineTo(xc, H);
    g.stroke();
    g.fillStyle = "#e6e8ee";
    g.beginPath();
    g.moveTo(xc - 5 * dpr, 0);
    g.lineTo(xc + 5 * dpr, 0);
    g.lineTo(xc, 7 * dpr);
    g.fill();

    // Playhead
    if (this.playPos !== null) {
      const xp = Math.round(sx(this.playPos)) + 0.5;
      g.strokeStyle = "#ff8a3d";
      g.lineWidth = 2 * dpr;
      g.beginPath();
      g.moveTo(xp, 0);
      g.lineTo(xp, H);
      g.stroke();
      g.lineWidth = 1;
    }
  }

  private drawLive() {
    const live = this.live!;
    const c = this.main;
    const g = c.getContext("2d")!;
    const W = c.width;
    const H = c.height;
    const dpr = window.devicePixelRatio || 1;
    const mid = H / 2;
    let lm = 0;
    for (let i = Math.max(0, live.peaks.length - 6000); i < live.peaks.length; i++) lm = Math.max(lm, Math.abs(live.peaks[i]));
    const amp = (H / 2 - 10 * dpr) * Math.min(8, Math.max(1, 0.9 / Math.max(lm, 1e-3)));
    g.fillStyle = "#160f12";
    g.fillRect(0, 0, W, H);
    const n = live.peaks.length / 2;
    const show = 30 * 100; // last 30 s (10 ms blocks)
    const first = Math.max(0, n - show);
    const colW = W / show;
    g.fillStyle = "#ff5a6e";
    for (let i = first; i < n; i++) {
      const x = (i - first) * colW;
      const hi = live.peaks[2 * i + 1];
      const lo = live.peaks[2 * i];
      const y0 = Math.max(0, mid - hi * amp);
      const y1 = Math.min(H, mid - lo * amp);
      g.fillRect(x, y0, Math.max(1, colW), Math.max(1, y1 - y0));
    }
    g.strokeStyle = "rgba(255,90,110,0.25)";
    g.beginPath();
    g.moveTo(0, mid + 0.5);
    g.lineTo(W, mid + 0.5);
    g.stroke();
  }

  private drawOverview() {
    const c = this.over;
    const g = c.getContext("2d")!;
    const W = c.width;
    const H = c.height;
    g.fillStyle = "#0e1014";
    g.fillRect(0, 0, W, H);
    const total = Math.max(this.len, SR * 5);
    const o = this.overview;
    if (o) {
      const k = this.vscale();
      g.fillStyle = "#3a5f5a";
      const cw = ((o.end - o.start) / total) * (W / o.cols);
      for (let i = 0; i < o.cols; i++) {
        const hi = o.data[2 * i + 1];
        const lo = o.data[2 * i];
        const y0 = H / 2 - Math.min(1, hi * k) * (H / 2 - 2);
        const y1 = H / 2 - Math.max(-1, lo * k) * (H / 2 - 2);
        g.fillRect(i * cw, y0, Math.max(1, cw), Math.max(1, y1 - y0));
      }
    }
    const x0 = (this.start / total) * W;
    const x1 = (this.end / total) * W;
    g.fillStyle = "rgba(255,255,255,0.08)";
    g.fillRect(x0, 0, x1 - x0, H);
    g.strokeStyle = "rgba(255,138,61,0.8)";
    g.strokeRect(x0 + 0.5, 0.5, Math.max(2, x1 - x0) - 1, H - 1);
    if (this.playPos !== null) {
      g.fillStyle = "#ff8a3d";
      g.fillRect((this.playPos / total) * W, 0, 2, H);
    }
  }
}
