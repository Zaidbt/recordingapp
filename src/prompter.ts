// Teleprompter: the script scrolls above the waveform while recording.
// It advances only while you speak (detected from the mic level), at your
// reading speed, so it waits for you during pauses and retakes.

const esc = (s: string) => s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]!);

export class Prompter {
  el: HTMLElement;
  onSave: (text: string) => void = () => {};
  private body: HTMLElement;
  private view: HTMLElement;
  private editor: HTMLTextAreaElement;
  private words: HTMLSpanElement[] = [];
  private text = "";
  private pos = 0; // word index (fractional) at the reading line
  private running = false;
  private editing = false;
  private wpm = Number(localStorage.getItem("prompterWpm2") || 110);
  private size = Number(localStorage.getItem("prompterSize") || 34);
  private follow = localStorage.getItem("prompterFollow") !== "0";
  private floor = -60;
  /** Recent voice level (peaks): "speaking" means close to it, not just above the room. */
  private voice = -30;
  /** Relative reading time of each word (long words take longer; mean = 1). */
  private weights: number[] = [];
  private hold = 0;
  private manualUntil = 0;
  private lastCur = -1;

  constructor(host: HTMLElement) {
    this.el = document.createElement("div");
    this.el.className = "prompter";
    this.el.innerHTML = `
      <div class="pr-bar">
        <span class="pr-title">📜 Texte</span>
        <button class="btn small ghost" data-a="edit">✎ Modifier</button>
        <span class="pr-sep"></span>
        <button class="btn small ghost" data-a="slower" title="Moins vite (↓)">−</button>
        <span class="pr-wpm" title="Vitesse de lecture"></span>
        <button class="btn small ghost" data-a="faster" title="Plus vite (↑)">+</button>
        <span class="pr-sep"></span>
        <button class="btn small ghost" data-a="smaller" title="Texte plus petit">A−</button>
        <button class="btn small ghost" data-a="bigger" title="Texte plus grand">A+</button>
        <label class="pr-follow" title="Le texte n'avance que quand tu parles, et t'attend pendant les pauses"><input type="checkbox" data-a="follow"/> Suit ma voix</label>
        <span class="spacer"></span>
        <button class="btn small ghost" data-a="top" title="Revenir au début du texte">↺ Début</button>
      </div>
      <div class="pr-wrap">
        <div class="pr-body">
          <div class="pr-view"></div>
          <textarea class="pr-editor" dir="auto" placeholder="Colle ou écris ton texte ici (ton histoire, ton script…).&#10;&#10;Pendant l'enregistrement, il défile tout seul à ta vitesse et t'attend quand tu fais une pause.&#10;Clique sur un mot pour repartir de là."></textarea>
        </div>
        <div class="pr-line"></div>
      </div>`;
    host.appendChild(this.el);
    this.body = this.el.querySelector(".pr-body")!;
    this.view = this.el.querySelector(".pr-view")!;
    this.editor = this.el.querySelector(".pr-editor")!;
    (this.el.querySelector('[data-a="follow"]') as HTMLInputElement).checked = this.follow;
    this.el.querySelector(".pr-bar")!.addEventListener("click", (e) => {
      const a = (e.target as HTMLElement).closest("[data-a]")?.getAttribute("data-a");
      if (a === "edit") this.setEditing(!this.editing);
      if (a === "slower") this.setWpm(this.wpm - 10);
      if (a === "faster") this.setWpm(this.wpm + 10);
      if (a === "smaller") this.setSize(this.size - 4);
      if (a === "bigger") this.setSize(this.size + 4);
      if (a === "top") this.jump(0);
    });
    (this.el.querySelector('[data-a="follow"]') as HTMLInputElement).onchange = (e) => {
      this.follow = (e.target as HTMLInputElement).checked;
      localStorage.setItem("prompterFollow", this.follow ? "1" : "0");
    };
    this.view.addEventListener("click", (e) => {
      const i = (e.target as HTMLElement).dataset?.i;
      if (i !== undefined) this.jump(Number(i));
    });
    this.body.addEventListener("wheel", () => {
      if (!this.editing) this.manualUntil = performance.now() + 1200;
    });
    this.editor.addEventListener("input", () => {
      this.text = this.editor.value;
      this.onSave(this.text);
    });
    this.setWpm(this.wpm);
    this.setSize(this.size);
  }

  get visible() {
    return !this.el.classList.contains("hidden");
  }

  show(on: boolean) {
    this.el.classList.toggle("hidden", !on);
    if (on) requestAnimationFrame(() => this.scrollTo(true));
  }

  setText(t: string) {
    this.text = t;
    this.editor.value = t;
    this.render();
    if (!t.trim()) this.setEditing(true);
  }

  get isEditing() {
    return this.editing;
  }

  setEditing(on: boolean) {
    this.editing = on;
    this.el.classList.toggle("editing", on);
    (this.el.querySelector('[data-a="edit"]') as HTMLElement).textContent = on ? "✓ Terminé" : "✎ Modifier";
    if (on) {
      this.editor.focus();
    } else {
      this.text = this.editor.value;
      this.onSave(this.text);
      this.render();
    }
  }

  setWpm(v: number) {
    this.wpm = Math.max(60, Math.min(300, v));
    localStorage.setItem("prompterWpm2", String(this.wpm));
    (this.el.querySelector(".pr-wpm") as HTMLElement).textContent = `${this.wpm} mots/min`;
  }

  faster(d: number) {
    this.setWpm(this.wpm + d);
  }

  setSize(v: number) {
    this.size = Math.max(18, Math.min(72, v));
    localStorage.setItem("prompterSize", String(this.size));
    this.view.style.fontSize = `${this.size}px`;
    this.scrollTo(true);
  }

  /** Recording started: scroll from the current position. */
  start() {
    if (this.editing) this.setEditing(false);
    this.running = true;
    this.el.classList.add("running");
    this.hold = 0;
    this.voice = -30;
  }

  stop() {
    this.running = false;
    this.el.classList.remove("running");
  }

  jump(i: number) {
    this.pos = Math.max(0, Math.min(this.words.length, i));
    this.highlight();
    this.scrollTo(true);
  }

  /** Called ~25 times a second with the mic level (dBFS). */
  tick(dt: number, levelDb: number) {
    if (!this.running || this.editing || !this.words.length) return;
    // Room level: follows quiet moments quickly, rises slowly.
    this.floor = levelDb < this.floor ? levelDb : this.floor + dt * 2;
    // Voice level: jumps up with the voice, slowly forgets it.
    this.voice = levelDb > this.voice ? levelDb : Math.max(this.voice - dt * 3, this.floor + 20);
    // Speaking = near your voice level, not a breath or a noise in a quiet room.
    const speaking = levelDb > Math.max(this.floor + 15, this.voice - 18, -60);
    this.hold = speaking ? 0.25 : Math.max(0, this.hold - dt);
    const now = performance.now();
    if (now < this.manualUntil) {
      // The user scrolls by hand: the reading line follows the view.
      this.pos = this.wordAtLine();
      this.highlight();
      return;
    }
    if (!this.follow || this.hold > 0) {
      const w = this.weights[Math.min(this.weights.length - 1, Math.floor(this.pos))] || 1;
      this.pos = Math.min(this.words.length, this.pos + ((this.wpm / 60) * dt) / w);
    }
    this.highlight();
    this.scrollTo(false, dt);
  }

  private render() {
    const paras = this.text.split(/\n/);
    let i = 0;
    const html: string[] = [];
    for (const p of paras) {
      const parts = p.split(/(\s+)/).filter((x) => x.length);
      const line = parts.map((w) => (/^\s+$/.test(w) ? w : `<span data-i="${i++}">${esc(w)}</span>`)).join("");
      html.push(`<p dir="auto">${line || "&nbsp;"}</p>`);
    }
    this.view.innerHTML = html.join("") + `<div class="pr-end">— fin du texte —</div>`;
    this.words = Array.from(this.view.querySelectorAll("span[data-i]"));
    // Arabic short vowels / tatweel and punctuation don't take reading time.
    const raw = this.words.map((w) => {
      const n = (w.textContent || "").replace(/[\u064B-\u0652\u0640.,;:!?…«»"'()\-–—،؛؟]/g, "").length;
      return Math.max(0.5, Math.min(2.2, n / 5));
    });
    const mean = raw.reduce((a, b) => a + b, 0) / Math.max(1, raw.length);
    this.weights = raw.map((w) => w / (mean || 1));
    this.pos = Math.min(this.pos, this.words.length);
    this.lastCur = -1;
    this.highlight();
    requestAnimationFrame(() => this.scrollTo(true));
  }

  private highlight() {
    const cur = Math.floor(this.pos);
    if (cur === this.lastCur) return;
    const lo = Math.min(cur, this.lastCur < 0 ? 0 : this.lastCur);
    const hi = Math.max(cur, this.lastCur < 0 ? this.words.length : this.lastCur) + 1;
    for (let k = Math.max(0, lo - 1); k < Math.min(this.words.length, hi); k++) {
      this.words[k].classList.toggle("done", k < cur);
      this.words[k].classList.toggle("cur", k === cur);
    }
    this.lastCur = cur;
  }

  private lineY() {
    return this.body.clientHeight * 0.33;
  }

  private wordAtLine(): number {
    const y = this.body.scrollTop + this.lineY();
    let best = 0;
    for (let k = 0; k < this.words.length; k++) {
      if (this.words[k].offsetTop <= y) best = k;
      else break;
    }
    return best;
  }

  private scrollTo(instant: boolean, dt = 0) {
    if (!this.words.length) return;
    const w = this.words[Math.min(this.words.length - 1, Math.floor(this.pos))];
    const target = w.offsetTop + w.offsetHeight / 2 - this.lineY();
    const cur = this.body.scrollTop;
    this.body.scrollTop = instant ? target : cur + (target - cur) * Math.min(1, dt * 5);
  }
}
