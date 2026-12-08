import { call, pickAudioFile, pickFolder, pickSavePath, isTauri } from "./api";
import { Prompter } from "./prompter";
import type { Home, InputDevice, NoiseView, Params, Poll, ProjectView } from "./api";
import { Waveform, fmtTime } from "./waveform";
import { SECTIONS, TARGETS, drawEq, analysisRows } from "./panel";

const SR = 48000;
const $ = <T extends HTMLElement = HTMLElement>(sel: string, root: ParentNode = document) => root.querySelector(sel) as T;
const app = $("#app");

function h(html: string): HTMLElement {
  const t = document.createElement("template");
  t.innerHTML = html.trim();
  return t.content.firstElementChild as HTMLElement;
}

function esc(s: string) {
  return s.replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]!);
}

// ---------------------------------------------------------------- toasts

function toast(msg: string, kind: "info" | "error" = "info", action?: { label: string; run: () => void }) {
  if (!msg) return;
  const box = $("#toasts") ?? document.body.appendChild(h(`<div id="toasts"></div>`));
  const t = h(`<div class="toast ${kind}"><span>${esc(msg)}</span></div>`);
  if (action) {
    const b = h(`<button class="link">${esc(action.label)}</button>`);
    b.onclick = action.run;
    t.appendChild(b);
  }
  box.appendChild(t);
  setTimeout(() => t.classList.add("out"), kind === "error" ? 7000 : 4200);
  setTimeout(() => t.remove(), kind === "error" ? 7600 : 4800);
}

async function safe<T>(p: Promise<T>): Promise<T | undefined> {
  try {
    return await p;
  } catch (e) {
    toast(String(e), "error");
    return undefined;
  }
}

// ---------------------------------------------------------------- home screen

async function showHome() {
  stopPolling();
  const home = await call<Home>("home");
  const fmtDur = (s: number) => (s < 60 ? `${Math.round(s)} s` : `${Math.floor(s / 60)} min ${String(Math.round(s % 60)).padStart(2, "0")}`);
  const fmtDate = (t: number) => new Date(t * 1000).toLocaleString("fr-FR", { dateStyle: "medium", timeStyle: "short" });
  app.innerHTML = "";
  const el = h(`
    <div class="home">
      <div class="home-card">
        <div class="brand big"><span class="logo"></span>Vox <b>Studio</b></div>
        <p class="tagline">Enregistre, nettoie et masterise tes voix off. Automatiquement.</p>
        <form class="new-project">
          <input name="name" placeholder="Nom du nouveau projet (ex : Documentaire les abysses)" autocomplete="off" />
          <button class="btn primary" type="submit">Créer</button>
        </form>
        <div class="recent-title">
          <span>Projets récents</span>
          ${isTauri ? `<button class="btn ghost small" id="open-folder">Ouvrir un dossier…</button>` : ""}
        </div>
        <div class="recent">
          ${
            home.projects.length
              ? home.projects
                  .map(
                    (p) => `<button class="recent-item" data-path="${esc(p.path)}">
                <span class="rname">${esc(p.name)}</span>
                <span class="rmeta">${fmtDur(p.seconds)} · ${fmtDate(p.modified)}</span></button>`,
                  )
                  .join("")
              : `<div class="empty">Aucun projet pour l'instant.</div>`
          }
        </div>
        <div class="home-foot">Projets enregistrés dans <code>${esc(home.projects_dir)}</code></div>
      </div>
    </div>`);
  app.appendChild(el);
  const form = $("form", el) as HTMLFormElement;
  const input = $<HTMLInputElement>("input", form);
  input.focus();
  form.onsubmit = async (e) => {
    e.preventDefault();
    const name = input.value.trim() || `Voix off du ${new Date().toLocaleDateString("fr-FR")}`;
    const p = await safe(call<ProjectView>("create_project", { name }));
    if (p) showEditor(p);
  };
  el.querySelectorAll<HTMLElement>(".recent-item").forEach((b) => {
    b.onclick = async () => {
      const p = await safe(call<ProjectView>("open_project", { path: b.dataset.path }));
      if (p) showEditor(p);
    };
  });
  const of = el.querySelector<HTMLElement>("#open-folder");
  if (of)
    of.onclick = async () => {
      const dir = await pickFolder();
      if (!dir) return;
      const p = await safe(call<ProjectView>("open_project", { path: dir }));
      if (p) showEditor(p);
    };
}

// ---------------------------------------------------------------- editor state

let project: ProjectView;
let wave: Waveform;
let lastRevision = 0;
let pollTimer = 0;
let polling = false;
let playing = false;
let recording = false;
let livePeaks: number[] = [];
let bypass = false;
let advanced = localStorage.getItem("advanced") === "1";
let recMode: "append" | "cursor" | "replace" = (localStorage.getItem("recMode") as any) || "append";
let busy = false;
let prompter: Prompter | null = null;
let countdownTimer = 0;
let lastTick = performance.now();
const EFFECTS = [
  { id: "telephone", icon: "📞", name: "Téléphone", desc: "Appel téléphonique : bande 300-3400 Hz, légère saturation" },
  { id: "walkie_talkie", icon: "📻", name: "Talkie-walkie / radio police", desc: "Bande étroite et saturée, petit « pshht » à la fin" },
  { id: "old_radio", icon: "🎙️", name: "Vieille radio (années 40)", desc: "Son de poste ancien, chaud, avec des craquements" },
  { id: "megaphone", icon: "📢", name: "Mégaphone", desc: "Perçant, saturé, avec un écho de rue" },
  { id: "through_wall", icon: "🚪", name: "Derrière un mur / une porte", desc: "Étouffé, dans la pièce d'à côté" },
  { id: "underwater", icon: "🌊", name: "Sous l'eau", desc: "Très étouffé, qui ondule" },
  { id: "inner_voice", icon: "💭", name: "Pensée / souvenir", desc: "Voix intérieure, douce réverbération" },
  { id: "cathedral", icon: "⛪", name: "Cathédrale / grotte", desc: "Grande réverbération qui résonne après la phrase" },
  { id: "robot", icon: "🤖", name: "Robot / IA", desc: "Voix métallique" },
  { id: "giant", icon: "👹", name: "Géant / monstre", desc: "Voix plus grave (-6 demi-tons), plus grosse" },
  { id: "goblin", icon: "🧚", name: "Petit personnage / lutin", desc: "Voix plus aiguë (+5 demi-tons)" },
  { id: "ghost", icon: "👻", name: "Fantôme", desc: "Lointain, flottant, immense réverbération" },
];
let silenceCfg = { maxS: 0.8, keepS: 0.45, thresholdDb: -32 };

function stopPolling() {
  clearInterval(pollTimer);
  pollTimer = 0;
}

function showEditor(p: ProjectView) {
  project = p;
  lastRevision = p.revision;
  app.innerHTML = "";
  const el = h(`
  <div class="editor">
    <header class="topbar">
      <button class="brand" id="home" title="Accueil / projets"><span class="logo"></span>Vox <b>Studio</b></button>
      <div class="pname" id="pname"></div>
      <div class="spacer"></div>
      <button class="btn ghost" id="text-toggle" title="Afficher ton texte qui défile pendant l'enregistrement (T)">📜 Texte</button>
      <button class="btn ghost" id="music-btn" title="Musique de fond sous ta voix (U)">🎵 Musique</button>
      <button class="btn ghost" id="import" title="Importer un fichier audio (wav, mp3, m4a…)">⤓ Importer</button>
      <button class="btn primary" id="export" title="Exporter (Ctrl+E)">⇪ Exporter</button>
    </header>

    <section class="transport">
      <div class="rec-group">
        <button class="rec-btn" id="rec" title="Enregistrer (R)"><span class="dot"></span><span class="rec-label">REC</span></button>
        <div class="rec-opts">
          <label class="mini">Où enregistrer · décompte</label>
          <div class="rec-row">
          <select id="rec-mode">
            <option value="append">À la fin du projet</option>
            <option value="cursor">Insérer au curseur</option>
            <option value="replace">Remplacer depuis le curseur</option>
          </select>
          <select id="countdown" title="Décompte avant que l'enregistrement commence vraiment">
            <option value="0">⏱ 0 s</option><option value="2">⏱ 2 s</option><option value="3">⏱ 3 s</option><option value="5">⏱ 5 s</option>
          </select>
          </div>
        </div>
      </div>
      <div class="play-group">
        <button class="tbtn" id="to-start" title="Début (Origine)">⏮</button>
        <button class="tbtn big" id="play" title="Lecture / pause (Espace)">▶</button>
        <button class="tbtn" id="stop" title="Stop">■</button>
        <div class="clock"><span id="t-now">0:00.0</span><span class="sep">/</span><span id="t-len">0:00.0</span></div>
      </div>
      <div class="ab" title="Comparer avant / après (A)">
        <button id="ab-orig">Original</button><button id="ab-proc" class="on">Traité ✨</button>
      </div>
      <div class="spacer"></div>
      <div class="input-group">
        <div class="input-row">
          <select id="dev" title="Carte son / micro"></select>
          <select id="chan" title="Entrée de la carte son où est branché le micro"></select>
        </div>
        <div class="meters" id="meters"></div>
      </div>
    </section>

    <section class="wave-area">
      <canvas class="overview" id="overview"></canvas>
      <div id="prompter-host"></div>
      <div class="main-wrap">
        <div class="countdown" id="countdown-ov"></div>
        <canvas class="main" id="main"></canvas>
        <div class="rec-overlay" id="rec-overlay"><span class="rec-dot"></span><span id="rec-time">0:00</span><span class="rec-hint">Enregistrement… R ou Espace pour arrêter</span></div>
      </div>
      <div class="edit-bar">
        <button class="btn small" id="cut" title="Supprimer la sélection (Suppr)">✂ Couper</button>
        <button class="btn small" id="crop" title="Garder seulement la sélection">⌗ Garder</button>
        <button class="btn small" id="declick" title="Réparer un clic de bouche : sélectionne grossièrement autour du clic puis C">🩹 Clic</button>
        <button class="btn small" id="fx" title="Effets de voix sur la sélection : téléphone, radio, monstre… (E)">🎭 Effets</button>
        <button class="btn small" id="mute" title="Rendre la sélection muette, sans changer la durée (M). Encore une fois = rétablir le son.">🔇 Muet</button>
        <button class="btn small" id="undo" title="Annuler (Ctrl+Z)">↶</button>
        <button class="btn small" id="redo" title="Rétablir (Ctrl+Y)">↷</button>
        <span class="divider"></span>
        <button class="btn small accent" id="silences" title="Raccourcir automatiquement les pauses trop longues">⏱ Pauses</button>
        <span class="sil-opts">
          &gt; <input type="number" id="sil-max" min="0.3" max="5" step="0.1" title="Les pauses plus longues que ça…" /> s → <input type="number" id="sil-keep" min="0.1" max="2" step="0.05" title="…sont raccourcies à cette durée" /> s
        </span>
        <span class="divider"></span>
        <button class="btn small accent" id="breaths" title="Trouve les respirations et les baisse (B)">🌬 Respirations</button>
        <select id="breath-red" class="small-select" title="Ce qu'on fait des respirations trouvées">
          <option value="12">-12 dB</option><option value="20">-20 dB</option><option value="99">muettes</option>
        </select>
        <div class="spacer"></div>
        <span class="sel-info" id="sel-info"></span>
        <button class="btn small ghost" id="zoom-out" title="Dézoomer (-)">−</button>
        <button class="btn small ghost" id="zoom-in" title="Zoomer (+)">+</button>
        <button class="btn small ghost" id="zoom-all" title="Tout afficher (0)">Tout</button>
      </div>
    </section>

    <aside class="panel" id="panel"></aside>

    <footer class="statusbar">
      <div class="job" id="job"><div class="job-bar"><div id="job-fill"></div></div><span id="job-label"></span></div>
      <div class="keys">Espace lecture · R enregistrer · glisser = sélection · Suppr couper · T texte · E effets · M muet · B respirations · Ctrl+Z annuler · molette = zoom · Maj+molette = défiler · A avant/après</div>
    </footer>
  </div>`);
  app.appendChild(el);

  wave = new Waveform($<HTMLCanvasElement>("#main"), $<HTMLCanvasElement>("#overview"));
  wave.onChange = updateSelectionInfo;
  wave.setLength(p.len, p.edit_points);
  wave.gains = p.gain_regions;
  wave.clicks = p.clicks;
  wave.showAll();

  $("#home").onclick = async () => {
    if (recording) return toast("Arrête l'enregistrement d'abord.", "error");
    await call("close_project");
    showHome();
  };
  $("#import").onclick = importAudio;
  $("#export").onclick = openExport;
  $("#rec").onclick = toggleRecord;
  $("#play").onclick = togglePlay;
  $("#stop").onclick = () => stopPlay(true);
  $("#to-start").onclick = () => {
    wave.cursor = 0;
    wave.sel = null;
    wave.setView(0, wave.span());
    if (playing) startPlay();
  };
  $("#ab-orig").onclick = () => setBypass(true);
  $("#ab-proc").onclick = () => setBypass(false);
  const rm = $<HTMLSelectElement>("#rec-mode");
  rm.value = recMode;
  rm.onchange = () => {
    recMode = rm.value as any;
    localStorage.setItem("recMode", recMode);
  };
  $("#cut").onclick = cutSelection;
  $("#crop").onclick = cropSelection;
  $("#mute").onclick = muteSelection;
  $("#fx").onclick = (e) => {
    e.stopPropagation();
    openEffects();
  };
  $("#declick").onclick = () => repairClick();
  const cd = $<HTMLSelectElement>("#countdown");
  cd.value = localStorage.getItem("countdown") ?? "3";
  cd.onchange = () => localStorage.setItem("countdown", cd.value);
  prompter = new Prompter($("#prompter-host"));
  prompter.onSave = (text) => {
    clearTimeout(scriptTimer);
    scriptTimer = window.setTimeout(() => call("set_script", { text }).catch(() => {}), 400);
  };
  prompter.show(localStorage.getItem("prompterOn") === "1");
  $("#text-toggle").classList.toggle("on", prompter.visible);
  $("#text-toggle").onclick = toggleText;
  $("#music-btn").onclick = openMusicDialog;
  call<string>("get_script").then((t) => prompter?.setText(t)).catch(() => {});
  $("#breaths").onclick = findBreaths;
  const br = $<HTMLSelectElement>("#breath-red");
  br.value = localStorage.getItem("breathRed") ?? "20";
  br.onchange = () => localStorage.setItem("breathRed", br.value);
  $("#undo").onclick = () => doEdit("undo");
  $("#redo").onclick = () => doEdit("redo");
  $("#zoom-in").onclick = () => wave.zoom(0.5);
  $("#zoom-out").onclick = () => wave.zoom(2);
  $("#zoom-all").onclick = () => wave.showAll();
  const sm = $<HTMLInputElement>("#sil-max");
  const sk = $<HTMLInputElement>("#sil-keep");
  sm.value = String(silenceCfg.maxS);
  sk.value = String(silenceCfg.keepS);
  sm.onchange = () => (silenceCfg.maxS = Math.max(0.3, Number(sm.value) || 0.8));
  sk.onchange = () => (silenceCfg.keepS = Math.max(0.1, Number(sk.value) || 0.45));
  const silBtn = $("#silences");
  silBtn.onmouseenter = previewSilences;
  silBtn.onmouseleave = () => {
    wave.silences = null;
    wave.invalidate();
  };
  silBtn.onclick = shortenSilences;

  renderPanel();
  updateProjectInfo();
  setupInputs();
  pollTimer = window.setInterval(pollOnce, 40);
}

function updateProjectInfo() {
  $("#pname").textContent = project.name;
  const mb = document.querySelector<HTMLElement>("#music-btn");
  if (mb) {
    mb.classList.toggle("on", !!project.music);
    mb.textContent = project.music ? "🎵 Musique ✔" : "🎵 Musique";
  }
  const md = document.querySelector<HTMLElement>(".modal.mu");
  if (md && md.dataset.has !== String(!!project.music)) openMusicDialog();
  $("#t-len").textContent = fmtTime(project.len);
  $<HTMLButtonElement>("#undo").disabled = !project.can_undo;
  $<HTMLButtonElement>("#redo").disabled = !project.can_redo;
  updateSelectionInfo();
}

function updateSelectionInfo() {
  const s = wave.sel;
  $("#sel-info").textContent = s ? `Sélection ${fmtTime(s.a)} → ${fmtTime(s.b)} (${((s.b - s.a) / SR).toFixed(2)} s)` : `Curseur ${fmtTime(wave.cursor)}`;
  $<HTMLButtonElement>("#cut").disabled = !s;
  $<HTMLButtonElement>("#crop").disabled = !s;
  $<HTMLButtonElement>("#mute").disabled = !s;
  const bb = $<HTMLButtonElement>("#breaths");
  const ex = s && s.b - s.a >= 0.1 * SR && s.b - s.a <= 3 * SR;
  bb.textContent = ex ? "🌬 Sons similaires" : "🌬 Respirations";
  bb.title = ex
    ? "Cherche dans tout l'enregistrement les sons qui ressemblent à ta sélection (une respiration) et les baisse (B)"
    : "Trouve automatiquement les respirations et les baisse (B). Astuce : sélectionne une respiration d'abord pour chercher celles qui lui ressemblent.";
  updateNoiseButton();
  if (!playing) $("#t-now").textContent = fmtTime(wave.cursor);
}

async function refreshProject() {
  const p = await call<ProjectView>("get_project");
  const lenChanged = p.len !== project.len || p.edit_points.join() !== project.edit_points.join();
  const paramsChanged = JSON.stringify(p.params) !== JSON.stringify(project.params) || JSON.stringify(p.noise) !== JSON.stringify(project.noise);
  project = p;
  if (lenChanged) wave.setLength(p.len, p.edit_points);
  wave.gains = p.gain_regions;
  wave.invalidate();
  updateProjectInfo();
  if (paramsChanged) renderPanel();
  else updatePanelInfo();
}

// ---------------------------------------------------------------- polling

async function pollOnce() {
  if (polling) return;
  polling = true;
  try {
    const st = await call<Poll>("poll", { liveFrom: livePeaks.length / 2 });
    // Meters
    drawMeters(st.levels, st.clipped);
    const now = performance.now();
    const ch = Number(($<HTMLSelectElement>("#chan") || { value: "0" }).value) || 0;
    prompter?.tick(Math.min(0.2, (now - lastTick) / 1000), st.levels[ch] ?? -90);
    lastTick = now;
    if (st.input_error) toast("Entrée audio : " + st.input_error, "error");
    // Recording
    if (st.recording !== recording) {
      recording = st.recording;
      document.body.classList.toggle("recording", recording);
      if (!recording) {
        wave.live = null;
        wave.invalidate();
        prompter?.stop();
      }
    }
    if (recording) {
      livePeaks.push(...st.live_peaks);
      wave.live = { peaks: livePeaks, seconds: st.rec_seconds };
      wave.invalidate();
      $("#rec-time").textContent = fmtTime(st.rec_seconds * SR, 0);
    }
    // Noise preview loops while its window is open
    previewTick(st.playing);
    // Playback
    if (playing && !st.playing) {
      playing = false;
      wave.playPos = null;
      $("#play").textContent = "▶";
      wave.invalidate();
    }
    if (st.playing && !previewMode) {
      wave.playPos = st.play_pos;
      wave.follow(st.play_pos);
      wave.invalidate();
      $("#t-now").textContent = fmtTime(st.play_pos);
    }
    // Background jobs
    const job = st.job;
    if (busy !== !!job && project?.noise) setTimeout(renderPanel, 0);
    busy = !!job;
    document.body.classList.toggle("busy", busy);
    $("#job").classList.toggle("on", busy);
    if (job) {
      $("#job-label").textContent = `${job.label}… ${Math.round(job.progress * 100)} %`;
      $<HTMLElement>("#job-fill").style.width = `${job.progress * 100}%`;
    }
    if (st.message) {
      const m = st.message;
      if (m.startsWith("Exporté : ")) {
        const path = m.slice("Exporté : ".length);
        toast(m, "info", { label: "Ouvrir le dossier", run: () => call("reveal", { path }) });
      } else toast(m, m.startsWith("Erreur") ? "error" : "info");
    }
    if (st.revision !== lastRevision) {
      lastRevision = st.revision;
      await refreshProject();
    }
  } catch (e) {
    console.error(e);
  } finally {
    polling = false;
  }
}

// ---------------------------------------------------------------- input / meters

let inputs: InputDevice[] = [];

async function setupInputs() {
  inputs = await call<InputDevice[]>("list_inputs");
  const dev = $<HTMLSelectElement>("#dev");
  const chan = $<HTMLSelectElement>("#chan");
  if (!inputs.length) {
    dev.innerHTML = `<option>Aucune entrée audio</option>`;
    return;
  }
  // Prefer the last used device, then an external interface, then the default.
  const saved = localStorage.getItem("inputDevice");
  const ext = inputs.find((d) => /arturia|minifuse|focusrite|scarlett|audient|motu|steinberg|presonus|universal audio|volt|ssl|behringer|interface/i.test(d.name));
  const pick = inputs.find((d) => d.name === saved) ?? ext ?? inputs.find((d) => d.is_default) ?? inputs[0];
  dev.innerHTML = inputs.map((d) => `<option value="${esc(d.name)}">${esc(d.name)}</option>`).join("");
  dev.value = pick.name;
  const fillChannels = (d: InputDevice) => {
    const savedCh = localStorage.getItem("inputChannel:" + d.name);
    const opts = [];
    for (let i = 0; i < d.channels; i++) opts.push(`<option value="${i}">Entrée ${i + 1}</option>`);
    if (d.channels > 1) opts.push(`<option value="-1">Mélange de toutes</option>`);
    chan.innerHTML = opts.join("");
    chan.value = savedCh ?? "0";
  };
  const apply = async () => {
    const d = inputs.find((x) => x.name === dev.value)!;
    localStorage.setItem("inputDevice", d.name);
    localStorage.setItem("inputChannel:" + d.name, chan.value);
    const r = await safe(call("select_input", { name: d.name, channel: Number(chan.value) }));
    if (r === undefined) $("#meters").innerHTML = "";
  };
  dev.onchange = () => {
    fillChannels(inputs.find((x) => x.name === dev.value)!);
    apply();
  };
  chan.onchange = apply;
  fillChannels(pick);
  apply();
}

function drawMeters(levels: number[], clipped: boolean) {
  const box = $("#meters");
  if (!box) return;
  if (box.children.length !== levels.length) {
    box.innerHTML = levels.map((_, i) => `<div class="meter"><span class="mlabel">${i + 1}</span><div class="mtrack"><div class="mfill"></div><div class="mpeak"></div></div></div>`).join("");
  }
  const sel = Number(($<HTMLSelectElement>("#chan") || { value: "0" }).value);
  levels.forEach((db, i) => {
    const m = box.children[i] as HTMLElement;
    const pct = Math.max(0, Math.min(100, ((db + 60) / 60) * 100));
    const fill = m.querySelector<HTMLElement>(".mfill")!;
    const prev = Number(fill.dataset.v ?? 0);
    const v = pct > prev ? pct : prev * 0.9 + pct * 0.1; // fast attack, slow fall
    fill.dataset.v = String(v);
    fill.style.width = `${v}%`;
    const pk = m.querySelector<HTMLElement>(".mpeak")!;
    const pv = Math.max(Number(pk.dataset.v ?? 0) - 0.4, pct);
    pk.dataset.v = String(pv);
    pk.style.left = `${pv}%`;
    m.classList.toggle("active", sel === -1 || sel === i);
    m.classList.toggle("hot", db > -6);
  });
  box.classList.toggle("clipped", clipped);
  if (clipped) toastOnce("Saturation ! Baisse le gain de ta carte son (bouton GAIN de l'entrée).");
}

let lastToastOnce = 0;
function toastOnce(msg: string) {
  if (Date.now() - lastToastOnce > 6000) {
    lastToastOnce = Date.now();
    toast(msg, "error");
  }
}

// ---------------------------------------------------------------- record / play

function cancelCountdown(): boolean {
  if (!countdownTimer) return false;
  clearInterval(countdownTimer);
  countdownTimer = 0;
  $("#countdown-ov").classList.remove("on");
  document.body.classList.remove("counting");
  return true;
}

async function toggleRecord() {
  if (cancelCountdown()) return;
  if (busy && !recording) return toast("Patiente : une opération est en cours.", "error");
  if (recording) {
    await safe(call("record_stop"));
    prompter?.stop();
    return;
  }
  stopPlay(false);
  const secs = Number($<HTMLSelectElement>("#countdown").value);
  if (secs > 0) {
    const ov = $("#countdown-ov");
    let left = secs;
    ov.innerHTML = `<b>${left}</b><span>Prépare-toi… (R ou Échap pour annuler)</span>`;
    ov.classList.add("on");
    document.body.classList.add("counting");
    await new Promise<void>((resolve) => {
      countdownTimer = window.setInterval(() => {
        left--;
        if (left <= 0) {
          clearInterval(countdownTimer);
          countdownTimer = 0;
          ov.classList.remove("on");
          document.body.classList.remove("counting");
          resolve();
        } else ov.querySelector("b")!.textContent = String(left);
      }, 1000);
    });
    if (!document.body.contains(ov)) return;
  }
  await startRecording();
}

async function startRecording() {
  let at = project.len;
  let replace = false;
  if (recMode === "cursor") at = wave.cursor;
  if (recMode === "replace") {
    at = wave.cursor;
    replace = true;
  }
  livePeaks = [];
  const ok = await safe(call("record_start", { at: Math.round(at), replaceAfter: replace }));
  if (ok !== undefined) {
    recording = true;
    document.body.classList.add("recording");
    wave.live = { peaks: livePeaks, seconds: 0 };
    wave.invalidate();
    prompter?.start();
  }
}

async function startPlay() {
  const s = wave.sel;
  const from = Math.round(s ? s.a : wave.cursor >= project.len ? 0 : wave.cursor);
  const to = s ? Math.round(s.b) : null;
  const ok = await safe(call("play", { from, to }));
  if (ok !== undefined) {
    playing = true;
    wave.playPos = from;
    $("#play").textContent = "❚❚";
  }
}

async function stopPlay(rewind: boolean) {
  if (!playing) return;
  const pos = await call<number>("stop");
  playing = false;
  $("#play").textContent = "▶";
  if (!rewind && !wave.sel) wave.cursor = Math.round(Math.min(pos, project.len));
  wave.playPos = null;
  wave.invalidate();
  updateSelectionInfo();
}

function togglePlay() {
  if (recording) return toggleRecord();
  if (playing) stopPlay(false);
  else startPlay();
}

function setBypass(b: boolean) {
  bypass = b;
  $("#ab-orig").classList.toggle("on", b);
  $("#ab-proc").classList.toggle("on", !b);
  call("set_bypass", { bypass: b });
}

// ---------------------------------------------------------------- editing

async function doEdit(cmd: string, args: Record<string, unknown> = {}) {
  if (busy || recording) return;
  if (playing) await stopPlay(false);
  const msg = await safe(call<string>(cmd, args));
  if (msg) toast(msg);
  await refreshProject();
}

async function cutSelection() {
  const s = wave.sel;
  if (!s || s.b - s.a < 10) return;
  wave.sel = null;
  wave.cursor = s.a;
  await doEdit("delete_range", { start: Math.round(s.a), end: Math.round(s.b) });
}

async function muteSelection() {
  const s = wave.sel;
  if (!s || s.b - s.a < 10) return toast("Sélectionne d'abord le passage à rendre muet.", "error");
  await doEdit("toggle_mute", { start: Math.round(s.a), end: Math.round(s.b) });
}

async function findBreaths() {
  if (project.len === 0) return toast("Enregistre d'abord un peu de voix.", "error");
  if (busy || recording) return toast("Patiente : une opération est en cours.", "error");
  const s = wave.sel;
  const ex = s && s.b - s.a >= 0.1 * SR && s.b - s.a <= 3 * SR;
  const reduceDb = Number($<HTMLSelectElement>("#breath-red").value);
  if (ex) wave.sel = null;
  await safe(call("find_breaths", { start: ex ? Math.round(s!.a) : null, end: ex ? Math.round(s!.b) : null, reduceDb }));
}

async function cropSelection() {
  const s = wave.sel;
  if (!s) return;
  wave.sel = null;
  wave.cursor = 0;
  await doEdit("crop", { start: Math.round(s.a), end: Math.round(s.b) });
  wave.showAll();
}

async function previewSilences() {
  if (project.len === 0) return;
  const s = await safe(call<number[]>("preview_silences", { maxS: silenceCfg.maxS, thresholdDb: silenceCfg.thresholdDb }));
  if (s) {
    wave.silences = s;
    wave.invalidate();
    const n = s.length / 2;
    let total = 0;
    for (let i = 0; i < s.length; i += 2) total += Math.max(0, s[i + 1] - s[i] - silenceCfg.keepS * SR);
    $("#silences").title = n ? `${n} pauses trop longues (en rouge) · ${(total / SR).toFixed(1)} s à gagner` : "Aucune pause trop longue";
  }
}

async function shortenSilences() {
  wave.silences = null;
  await doEdit("shorten_silences", { maxS: silenceCfg.maxS, keepS: silenceCfg.keepS, thresholdDb: silenceCfg.thresholdDb });
}

// ---------------------------------------------------------------- processing panel

let paramTimer = 0;
let scriptTimer = 0;

function toggleText() {
  if (!prompter) return;
  prompter.show(!prompter.visible);
  localStorage.setItem("prompterOn", prompter.visible ? "1" : "0");
  $("#text-toggle").classList.toggle("on", prompter.visible);
  wave.invalidate();
  window.dispatchEvent(new Event("resize"));
}

async function repairClick() {
  const s = wave.sel;
  if (!s || s.b - s.a < 16) return toast("Sélectionne grossièrement autour du clic (même 200 ms), puis C.", "error");
  if (busy || recording) return toast("Patiente : une opération est en cours.", "error");
  await safe(call("repair_click", { start: Math.round(s.a), end: Math.round(s.b) }));
}

function openEffects() {
  document.querySelector(".fx-menu")?.remove();
  const s = wave.sel;
  if (!s || s.b - s.a < 0.05 * SR) return toast("Sélectionne d'abord le passage à transformer (par exemple la réplique d'un personnage).", "error");
  if (busy || recording) return toast("Patiente : une opération est en cours.", "error");
  const menu = h(`<div class="fx-menu">
    <div class="fx-head">Effet sur la sélection (${((s.b - s.a) / SR).toFixed(1)} s)</div>
    ${EFFECTS.map((f) => `<button class="fx-item" data-id="${f.id}"><span class="fx-icon">${f.icon}</span><span><b>${f.name}</b><small>${f.desc}</small></span></button>`).join("")}
    <div class="fx-foot">Ctrl+Z pour revenir à ta voix normale</div>
  </div>`);
  document.body.appendChild(menu);
  const r = $("#fx").getBoundingClientRect();
  menu.style.left = `${Math.max(8, Math.min(window.innerWidth - menu.offsetWidth - 8, r.left))}px`;
  menu.style.top = `${Math.max(8, r.top - menu.offsetHeight - 8)}px`;
  menu.onclick = async (e) => {
    const b = (e.target as HTMLElement).closest<HTMLElement>(".fx-item");
    if (!b) return;
    const f = EFFECTS.find((x) => x.id === b.dataset.id)!;
    menu.remove();
    await safe(call("apply_effect", { start: Math.round(s.a), end: Math.round(s.b), effect: f.id, label: f.name }));
  };
  setTimeout(() => {
    const close = (ev: Event) => {
      if (!menu.contains(ev.target as Node)) {
        menu.remove();
        document.removeEventListener("mousedown", close);
      }
    };
    document.addEventListener("mousedown", close);
  });
}

function renderPanel() {
  const panel = $("#panel");
  const p = project.params;
  const target = TARGETS.find((t) => t.v === p.target_lufs) ? p.target_lufs : TARGETS[0].v;
  panel.innerHTML = "";
  const el = h(`<div class="panel-inner">
    <div class="auto-card ${project.auto_enabled ? "is-auto" : ""}">
      <div class="auto-head">
        <div>
          <div class="auto-title">Traitement ${project.auto_enabled ? "automatique" : "manuel"}</div>
          <div class="auto-sub">${project.auto_enabled ? "Réglé selon ta voix et ta pièce. Touche un réglage pour passer en manuel." : "Tes réglages. Clique sur Auto pour revenir aux réglages calculés."}</div>
        </div>
        <button class="btn auto" id="auto">✨ Auto</button>
      </div>
      <label class="target">Volume final
        <select id="target">${TARGETS.map((t) => `<option value="${t.v}">${t.label}</option>`).join("")}</select>
      </label>
    </div>
    <div class="analysis" id="analysis"></div>
    <div class="eq-wrap"><canvas id="eq"></canvas></div>
    <div id="sections"></div>
    <label class="adv-toggle"><input type="checkbox" id="adv" ${advanced ? "checked" : ""}/> Réglages avancés</label>
  </div>`);
  panel.appendChild(el);
  $<HTMLSelectElement>("#target", el).value = String(target);
  $<HTMLSelectElement>("#target", el).onchange = (e) => {
    project.params.target_lufs = Number((e.target as HTMLSelectElement).value);
    sendParams(false);
  };
  $("#auto", el).onclick = async () => {
    if (project.len === 0) return toast("Enregistre ou importe d'abord un peu de voix.", "error");
    await safe(call("run_auto"));
  };
  $<HTMLInputElement>("#adv", el).onchange = (e) => {
    advanced = (e.target as HTMLInputElement).checked;
    localStorage.setItem("advanced", advanced ? "1" : "0");
    renderPanel();
  };
  const secs = $("#sections", el);
  for (const sec of SECTIONS) {
    const s = h(`<div class="section"><div class="sec-title">${sec.icon} ${sec.title}</div></div>`);
    if (sec.title === "Nettoyage") s.appendChild(noiseCard());
    for (const sl of sec.sliders) {
      if (sl.advanced && !advanced) continue;
      const v = p[sl.key];
      const row = h(`<div class="slider" title="${esc(sl.help)}">
        <div class="slabel"><span>${sl.label}</span><span class="sval">${sl.fmt(v)}</span></div>
        <input type="range" min="${sl.min}" max="${sl.max}" step="${sl.step}" value="${v}" />
      </div>`);
      const input = $<HTMLInputElement>("input", row);
      const val = $(".sval", row);
      const paint = () => {
        const f = ((Number(input.value) - sl.min) / (sl.max - sl.min)) * 100;
        input.style.setProperty("--f", `${f}%`);
      };
      paint();
      input.oninput = () => {
        const nv = Number(input.value);
        (project.params as any)[sl.key] = nv;
        val.textContent = sl.fmt(nv);
        paint();
        drawEq($<HTMLCanvasElement>("#eq"), project.params);
        if (!sl.heavy) sendParams(true);
      };
      if (sl.heavy) input.onchange = () => sendParams(true);
      input.ondblclick = () => toast(sl.help);
      s.appendChild(row);
    }
    secs.appendChild(s);
  }
  requestAnimationFrame(() => drawEq($<HTMLCanvasElement>("#eq"), project.params));
  updatePanelInfo();
}

/** "Empreinte du bruit" card: learn the room noise on a selection, like FL Studio / Audacity. */
function noiseCard(): HTMLElement {
  const n = project.noise;
  const p = project.params;
  const working = busy && /bruit/i.test($("#job-label")?.textContent ?? "");
  let status: string;
  if (!n) status = `<span class="ns-none">Aucun bruit appris pour l'instant.</span>`;
  else if (working) status = `<span class="ns-work">⏳ Retrait du bruit en cours sur tout l'audio…</span>`;
  else if (!n.applied) status = `<span class="ns-warn">⚠ Réglé mais pas encore appliqué.</span>`;
  else if (p.nr_db <= 0) status = `<span class="ns-none">Bruit appris, réduction désactivée (0 dB).</span>`;
  else status = `<span class="ns-ok">✔ Retiré sur tout l'audio : −${Math.round(p.nr_db)} dB, seuil ${p.nr_sens.toFixed(1)}</span>`;
  const src = n ? (n.manual ? `appris sur ta sélection (${n.seconds.toFixed(1)} s)` : `appris automatiquement sur tes pauses`) : "";
  const card = h(`<div class="noise-card">
    <div class="noise-title">🎯 Bruit de fond (empreinte)</div>
    <div class="noise-sub">${status}</div>
    ${src ? `<div class="noise-tip">Bruit ${src}. Il s'applique aussi à tes prochains enregistrements de ce projet.</div>` : ""}
    <div class="noise-tip">1. Sélectionne 1 à 3 s où tu ne parles pas · 2. Apprends · 3. Règle en écoutant · 4. Applique.</div>
    <div class="noise-btns">
      <button class="btn small" id="nr-learn">🎯 Apprendre le bruit (sélection)</button>
      ${n ? `<button class="btn ghost small" id="nr-open">⚙ Réglages & écoute</button>` : ""}
      ${n && !n.applied && !working ? `<button class="btn ghost small" id="nr-apply">Appliquer</button>` : ""}
    </div>
  </div>`);
  $("#nr-learn", card).onclick = learnNoise;
  const op = card.querySelector<HTMLButtonElement>("#nr-open");
  if (op) op.onclick = () => openNoiseDialog();
  const ap = card.querySelector<HTMLButtonElement>("#nr-apply");
  if (ap) ap.onclick = () => safe(call("apply_nr"));
  updateNoiseButton(card);
  return card;
}

let previewMode: string | null = null;
let previewStarted = 0;
let previewArgs: { mode: string; at: number; nrDb: number; sens: number } | null = null;

async function startPreview(mode: string, at: number, nrDb: number, sens: number) {
  previewArgs = { mode, at, nrDb, sens };
  const ok = await safe(call("noise_preview", { mode, at: Math.round(at), nrDb, sens }));
  if (ok !== undefined) {
    previewMode = mode;
    previewStarted = performance.now();
    document.querySelectorAll<HTMLElement>(".nd-play").forEach((b) => b.classList.toggle("on", b.dataset.mode === mode));
  }
}

async function stopPreview() {
  previewMode = null;
  previewArgs = null;
  document.querySelectorAll<HTMLElement>(".nd-play").forEach((b) => b.classList.remove("on"));
  await call("stop").catch(() => {});
}

/** Called by the poll loop: loop the preview excerpt. */
function previewTick(playingNow: boolean) {
  if (previewMode && !document.querySelector(".modal.nd")) {
    stopPreview();
    return;
  }
  if (previewMode && previewArgs && !playingNow && performance.now() - previewStarted > 800) {
    const a = previewArgs;
    startPreview(a.mode, a.at, a.nrDb, a.sens);
  }
}

function drawNoise(cv: HTMLCanvasElement, v: NoiseView, sens: number) {
  const dpr = window.devicePixelRatio || 1;
  const W = (cv.width = cv.clientWidth * dpr);
  const H = (cv.height = cv.clientHeight * dpr);
  const g = cv.getContext("2d")!;
  g.fillStyle = "#121419";
  g.fillRect(0, 0, W, H);
  const thr = v.peak_db.map((d) => d + sens - 5);
  const hi = Math.max(...thr) + 8;
  const lo = Math.min(...v.mean_db) - 6;
  const x = (f: number) => (Math.log(f / 40) / Math.log(500)) * W;
  const y = (d: number) => ((hi - d) / (hi - lo)) * (H - 18 * dpr);
  g.font = `${10 * dpr}px system-ui, sans-serif`;
  g.fillStyle = "#596070";
  g.strokeStyle = "#20242c";
  for (const f of [100, 200, 500, 1000, 2000, 5000, 10000]) {
    g.beginPath();
    g.moveTo(x(f), 0);
    g.lineTo(x(f), H - 16 * dpr);
    g.stroke();
    g.fillText(f >= 1000 ? `${f / 1000}k` : `${f}`, x(f) + 3 * dpr, H - 4 * dpr);
  }
  const path = (d: number[]) => {
    g.beginPath();
    v.freqs.forEach((f, i) => (i ? g.lineTo(x(f), y(d[i])) : g.moveTo(x(f), y(d[i]))));
  };
  // Zone removed: everything under the threshold line.
  path(thr);
  g.lineTo(W, H - 16 * dpr);
  g.lineTo(0, H - 16 * dpr);
  g.closePath();
  g.fillStyle = "rgba(255,138,61,0.10)";
  g.fill();
  // Learned noise (average, filled) and its peaks.
  path(v.mean_db);
  g.lineTo(W, H - 16 * dpr);
  g.lineTo(0, H - 16 * dpr);
  g.closePath();
  g.fillStyle = "rgba(150,160,180,0.35)";
  g.fill();
  path(v.peak_db);
  g.strokeStyle = "rgba(190,200,215,0.7)";
  g.lineWidth = 1 * dpr;
  g.stroke();
  path(thr);
  g.strokeStyle = "#ff8a3d";
  g.lineWidth = 2 * dpr;
  g.stroke();
}

async function openNoiseDialog() {
  const v = await safe(call<NoiseView | null>("noise_view"));
  if (!v) return toast("Apprends d'abord le bruit : sélectionne 1 à 3 s sans voix, puis « Apprendre le bruit ».", "error");
  document.querySelector(".modal-bg")?.remove();
  let nr = v.nr_db > 0 ? v.nr_db : 24;
  let sens = v.sens;
  const at = Math.round(Math.min(wave.cursor, Math.max(0, project.len - 12 * SR)));
  const modal = h(`<div class="modal-bg"><div class="modal nd">
    <h2>🎯 Réduction du bruit de fond</h2>
    <div class="nd-sub">Bruit ${v.manual ? `appris sur ta sélection (${v.seconds.toFixed(1)} s)` : "appris automatiquement sur tes pauses"}.
      Les réglages s'appliquent à <b>tout l'audio</b> du projet, et aux prochains enregistrements.</div>
    <canvas class="nd-spec" id="nd-spec"></canvas>
    <div class="nd-legend"><span class="lg mean"></span>Bruit appris <span class="lg peak"></span>Ses pics <span class="lg thr"></span>Seuil : tout ce qui est sous la ligne orange est retiré</div>
    <div class="nd-slider">
      <div class="slabel"><span>Intensité de la réduction</span><span class="sval" id="nd-nr-v"></span></div>
      <input type="range" id="nd-nr" min="0" max="40" step="1" value="${nr}" />
      <div class="nd-help">De combien le bruit est baissé. 20-30 dB = très propre, 40 dB = silence presque total.</div>
    </div>
    <div class="nd-slider">
      <div class="slabel"><span>Seuil</span><span class="sval" id="nd-sens-v"></span></div>
      <input type="range" id="nd-sens" min="0" max="12" step="0.5" value="${sens}" />
      <div class="nd-help">Plus haut = retire aussi les bruits plus forts (« tch », souffle). Trop haut = les fins de mots s'étouffent.</div>
    </div>
    <div class="nd-listen">
      <span class="nd-lbl">Écouter 12 s à partir du curseur (${fmtTime(at, 0)}) :</span>
      <button class="btn small nd-play" data-mode="before">▶ Avant</button>
      <button class="btn small nd-play" data-mode="after">▶ Après</button>
      <button class="btn small nd-play" data-mode="removed">▶ Bruit retiré</button>
      <button class="btn small ghost" id="nd-stop">■</button>
    </div>
    <div class="nd-help">Astuce : dans <b>« Bruit retiré »</b> tu ne dois entendre que du souffle. Si tu entends ta voix, baisse le seuil.</div>
    <div class="modal-actions">
      <button class="btn ghost small" id="nd-reset">Valeurs conseillées</button>
      <div class="spacer"></div>
      <button class="btn ghost" id="nd-close">Fermer</button>
      <button class="btn primary" id="nd-apply">✔ Appliquer à tout l'audio</button>
    </div>
  </div></div>`);
  document.body.appendChild(modal);
  const cv = $<HTMLCanvasElement>("#nd-spec", modal);
  const nrIn = $<HTMLInputElement>("#nd-nr", modal);
  const sensIn = $<HTMLInputElement>("#nd-sens", modal);
  const paint = () => {
    $("#nd-nr-v", modal).textContent = nr === 0 ? "off" : `−${nr} dB`;
    $("#nd-sens-v", modal).textContent = `${sens.toFixed(1)} dB`;
    for (const [inp, lo, hi] of [[nrIn, 0, 40], [sensIn, 0, 12]] as const) inp.style.setProperty("--f", `${((Number(inp.value) - lo) / (hi - lo)) * 100}%`);
    drawNoise(cv, v, sens);
  };
  requestAnimationFrame(paint);
  let t = 0;
  const changed = () => {
    nr = Number(nrIn.value);
    sens = Number(sensIn.value);
    paint();
    clearTimeout(t);
    if (previewMode && previewMode !== "before") t = window.setTimeout(() => startPreview(previewMode!, at, nr, sens), 250);
  };
  nrIn.oninput = changed;
  sensIn.oninput = changed;
  modal.querySelectorAll<HTMLElement>(".nd-play").forEach((b) => (b.onclick = () => startPreview(b.dataset.mode!, at, nr, sens)));
  $("#nd-stop", modal).onclick = stopPreview;
  $("#nd-reset", modal).onclick = () => {
    nrIn.value = "24";
    sensIn.value = "6";
    changed();
  };
  const close = async () => {
    await stopPreview();
    modal.remove();
  };
  $("#nd-close", modal).onclick = close;
  modal.onclick = (e) => {
    if (e.target === modal) close();
  };
  $("#nd-apply", modal).onclick = async () => {
    await close();
    await safe(call("apply_noise", { nrDb: nr, sens }));
  };
}

function updateNoiseButton(root: ParentNode = document) {
  const b = root.querySelector<HTMLButtonElement>("#nr-learn");
  if (!b) return;
  const s = wave?.sel;
  const ok = !!s && s.b - s.a >= 0.3 * SR;
  b.disabled = !ok;
  b.title = ok ? "Analyse ce passage comme « bruit seul », puis le retire de tout l'enregistrement." : "Sélectionne d'abord au moins 0,3 s sans voix.";
}

async function learnNoise() {
  const s = wave.sel;
  if (!s) return toast("Sélectionne d'abord un passage sans voix.", "error");
  if (busy || recording) return toast("Patiente : une opération est en cours.", "error");
  const msg = await safe(call<string>("learn_noise", { start: Math.round(s.a), end: Math.round(s.b), apply: false }));
  if (msg) {
    toast(msg + " Règle-le en l'écoutant, puis applique.");
    await refreshProject();
    openNoiseDialog();
  }
}

function updatePanelInfo() {
  const box = $("#analysis");
  if (!box) return;
  const rows = analysisRows(project);
  box.innerHTML = rows.length
    ? rows.map((r) => `<div class="arow ${r.tone}" title="${esc(r.hint)}"><span>${r.label}</span><b>${r.value}</b></div>`).join("")
    : `<div class="arow"><span>L'analyse de ta voix apparaîtra ici après le premier enregistrement.</span></div>`;
  const card = document.querySelector(".auto-card");
  if (card) {
    card.classList.toggle("is-auto", project.auto_enabled);
    $(".auto-title", card).textContent = `Traitement ${project.auto_enabled ? "automatique" : "manuel"}`;
  }
}

function sendParams(manual: boolean) {
  clearTimeout(paramTimer);
  if (manual && project.auto_enabled) {
    project.auto_enabled = false;
    updatePanelInfo();
    $(".auto-sub").textContent = "Tes réglages. Clique sur Auto pour revenir aux réglages calculés.";
  }
  const params: Params = { ...project.params };
  paramTimer = window.setTimeout(() => safe(call("set_params", { params, manual })), 60);
}

// ---------------------------------------------------------------- background music

async function pickMusic() {
  if (busy || recording) return;
  const path = await pickAudioFile();
  if (!path) return;
  await safe(call("import_music", { path }));
}

function openMusicDialog() {
  document.querySelector(".modal-bg")?.remove();
  const m = project.music;
  const modal = h(`<div class="modal-bg"><div class="modal mu" data-has="${!!m}">
    <h2>🎵 Musique de fond</h2>
    ${
      m
        ? `<div class="mu-file"><span class="mu-name">${esc(m.name)}</span><span class="mu-len">${fmtTime(m.seconds * SR, 0)}</span></div>
    <div class="nd-slider">
      <div class="slabel"><span>Volume de la musique</span><span class="sval" id="mu-vol-v"></span></div>
      <input type="range" id="mu-vol" min="-30" max="0" step="1" value="${m.volume_db}" />
      <div class="nd-help">Par rapport à ta voix. −12 dB = bien en fond, −20 dB = très discret, 0 = aussi fort que ta voix.</div>
    </div>
    <div class="nd-slider">
      <div class="slabel"><span>Baisse quand tu parles</span><span class="sval" id="mu-duck-v"></span></div>
      <input type="range" id="mu-duck" min="0" max="20" step="1" value="${m.duck_db}" />
      <div class="nd-help">La musique se baisse toute seule pendant que tu parles et remonte dans les pauses. 0 = jamais.</div>
    </div>
    <label class="mu-check"><input type="checkbox" id="mu-loop" ${m.looped ? "checked" : ""}/> Répéter la musique jusqu'à la fin de ta voix</label>
    <div class="nd-help">Fondu à l'entrée et fondu de sortie de 3 s à la fin. Lecture (Espace) et export « Traité » incluent la musique, en stéréo.</div>
    <div class="modal-actions">
      <button class="btn ghost small" id="mu-remove">🗑 Retirer</button>
      <button class="btn ghost small" id="mu-change">Changer de musique…</button>
      <div class="spacer"></div>
      <button class="btn primary" id="mu-close">OK</button>
    </div>`
        : `<div class="nd-sub">Ajoute un fichier (mp3, wav, m4a, flac, ogg). Il est mis au bon volume automatiquement, se baisse quand tu parles, et tourne en boucle jusqu'à la fin.</div>
    <div class="modal-actions">
      <div class="spacer"></div>
      <button class="btn ghost" id="mu-close">Fermer</button>
      <button class="btn primary" id="mu-pick">🎵 Choisir une musique…</button>
    </div>`
    }
  </div></div>`);
  document.body.appendChild(modal);
  const close = () => modal.remove();
  modal.onclick = (e) => e.target === modal && close();
  $("#mu-close", modal).onclick = close;
  if (!m) {
    $("#mu-pick", modal).onclick = () => pickMusic();
    return;
  }
  $("#mu-change", modal).onclick = () => pickMusic();
  $("#mu-remove", modal).onclick = () => safe(call("remove_music"));
  const vol = $<HTMLInputElement>("#mu-vol", modal);
  const duck = $<HTMLInputElement>("#mu-duck", modal);
  const loop = $<HTMLInputElement>("#mu-loop", modal);
  let t = 0;
  const show = () => {
    $("#mu-vol-v", modal).textContent = `${vol.value} dB`;
    $("#mu-duck-v", modal).textContent = Number(duck.value) === 0 ? "jamais" : `−${duck.value} dB`;
  };
  const send = () => {
    show();
    window.clearTimeout(t);
    t = window.setTimeout(
      () => safe(call("set_music_mix", { volumeDb: Number(vol.value), duckDb: Number(duck.value), looped: loop.checked })),
      80,
    );
  };
  vol.oninput = send;
  duck.oninput = send;
  loop.onchange = send;
  show();
}

// ---------------------------------------------------------------- import / export

async function importAudio() {
  if (busy || recording) return;
  const path = await pickAudioFile();
  if (!path) return;
  await safe(call("import_audio", { path, at: Math.round(project.len) }));
}

async function openExport() {
  if (project.len === 0) return toast("Rien à exporter pour l'instant.", "error");
  if (busy) return toast("Patiente : une opération est en cours.", "error");
  const def = await call<string>("default_export_path");
  const sel = wave.sel;
  const modal = h(`<div class="modal-bg"><div class="modal">
    <h2>Exporter</h2>
    <label>Fichier
      <div class="path-row"><input id="ex-path" value="${esc(def)}" /><button class="btn ghost small" id="ex-browse">Parcourir…</button></div>
    </label>
    <div class="grid2">
      <label>Contenu
        <select id="ex-what"><option value="all">Tout le projet (${fmtTime(project.len, 0)})</option>${sel ? `<option value="sel">La sélection (${((sel.b - sel.a) / SR).toFixed(1)} s)</option>` : ""}</select>
      </label>
      <label>Son
        <select id="ex-proc"><option value="1">Traité ✨ (recommandé)</option><option value="0">Original, juste monté</option></select>
      </label>
      <label>Format
        <select id="ex-bits"><option value="24">WAV 24 bits (qualité max)</option><option value="16">WAV 16 bits (plus léger)</option></select>
      </label>
      <label>Canaux
        <select id="ex-ch"><option value="2">Stéréo (pour montage vidéo)</option><option value="1">Mono</option></select>
      </label>
    </div>
    <p class="note">48 kHz · volume final ${project.params.target_lufs} LUFS, pics ≤ ${project.params.ceiling_db} dBTP. Prêt pour Premiere, CapCut, DaVinci, FL Studio.</p>
    <div class="modal-actions"><button class="btn ghost" id="ex-cancel">Annuler</button><button class="btn primary" id="ex-go">Exporter</button></div>
  </div></div>`);
  document.body.appendChild(modal);
  const close = () => modal.remove();
  $("#ex-cancel", modal).onclick = close;
  modal.onclick = (e) => e.target === modal && close();
  $("#ex-browse", modal).onclick = async () => {
    const p = await pickSavePath($<HTMLInputElement>("#ex-path", modal).value);
    if (p) $<HTMLInputElement>("#ex-path", modal).value = p;
  };
  $("#ex-go", modal).onclick = async () => {
    const what = $<HTMLSelectElement>("#ex-what", modal).value;
    const req = {
      path: $<HTMLInputElement>("#ex-path", modal).value,
      channels: Number($<HTMLSelectElement>("#ex-ch", modal).value),
      bits: Number($<HTMLSelectElement>("#ex-bits", modal).value),
      processed: $<HTMLSelectElement>("#ex-proc", modal).value === "1",
      start: what === "sel" && sel ? Math.round(sel.a) : null,
      end: what === "sel" && sel ? Math.round(sel.b) : null,
    };
    close();
    await safe(call("export", { req }));
  };
}

// ---------------------------------------------------------------- keyboard

window.addEventListener("keydown", (e) => {
  if (!wave || !document.querySelector(".editor")) return;
  const tag = (e.target as HTMLElement).tagName;
  if (tag === "INPUT" && (e.target as HTMLInputElement).type !== "range") return;
  if (tag === "TEXTAREA") return;
  if (tag === "SELECT") return;
  if (document.querySelector(".modal-bg")) {
    if (e.key === "Escape") document.querySelector(".modal-bg")!.remove();
    return;
  }
  const ctrl = e.ctrlKey || e.metaKey;
  if (e.code === "Space") {
    e.preventDefault();
    togglePlay();
  } else if (e.key === "r" || e.key === "R") {
    if (!ctrl) {
      e.preventDefault();
      toggleRecord();
    }
  } else if (e.key === "Delete" || e.key === "Backspace") {
    e.preventDefault();
    cutSelection();
  } else if (ctrl && (e.key === "z" || e.key === "Z")) {
    e.preventDefault();
    doEdit(e.shiftKey ? "redo" : "undo");
  } else if (ctrl && (e.key === "y" || e.key === "Y")) {
    e.preventDefault();
    doEdit("redo");
  } else if (ctrl && (e.key === "e" || e.key === "E")) {
    e.preventDefault();
    openExport();
  } else if (e.key === "+" || e.key === "=") {
    wave.zoom(0.5);
  } else if (e.key === "-") {
    wave.zoom(2);
  } else if (e.key === "0") {
    wave.showAll();
  } else if (e.key === "Escape" && countdownTimer) {
    cancelCountdown();
  } else if ((e.key === "t" || e.key === "T") && !ctrl) {
    toggleText();
  } else if ((e.key === "e" || e.key === "E") && !ctrl) {
    openEffects();
  } else if ((e.key === "c" || e.key === "C") && !ctrl) {
    repairClick();
  } else if ((e.key === "u" || e.key === "U") && !ctrl) {
    openMusicDialog();
  } else if ((e.key === "ArrowUp" || e.key === "ArrowDown") && prompter?.visible) {
    e.preventDefault();
    prompter.faster(e.key === "ArrowUp" ? 10 : -10);
  } else if ((e.key === "m" || e.key === "M") && !ctrl) {
    muteSelection();
  } else if ((e.key === "b" || e.key === "B") && !ctrl) {
    findBreaths();
  } else if (e.key === "a" || e.key === "A") {
    setBypass(!bypass);
  } else if (e.key === "Escape") {
    wave.sel = null;
    wave.invalidate();
    updateSelectionInfo();
  } else if (e.key === "Home") {
    wave.cursor = 0;
    wave.setView(0, wave.span());
  } else if (e.key === "End") {
    wave.cursor = project.len;
    wave.setView(project.len - wave.span() * 0.9, project.len + wave.span() * 0.1);
  } else if (e.key === "ArrowLeft" || e.key === "ArrowRight") {
    const d = (e.key === "ArrowLeft" ? -1 : 1) * (e.shiftKey ? 5 : 1) * SR;
    wave.cursor = Math.round(Math.max(0, Math.min(project.len, wave.cursor + d)));
    wave.follow(wave.cursor);
    wave.invalidate();
    updateSelectionInfo();
    if (playing) startPlay();
  }
});

// Disable the browser context menu & text selection feel of a web page.
window.addEventListener("contextmenu", (e) => {
  if (isTauri) e.preventDefault();
});

showHome();
