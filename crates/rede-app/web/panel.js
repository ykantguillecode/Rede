"use strict";
// La ventana pequeña. Como en app.js, lo que viene de fuera se pone solo con textContent.
const invoke = window.__TAURI__.core.invoke;
const $ = (id) => document.getElementById(id);
const clean = (text) => String(text).replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, "");
let lang = "en";
let painted = "";
let tried = false;
// Lejos de los de la ventana principal: comparten el mapa de transferencias en Rust.
let lastId = 1000000;

const t = (key, values) => {
  let text = window.TEXTS[lang][key];
  for (const name in values || {}) text = text.replace("{" + name + "}", () => values[name]);
  return text;
};

function element(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text) node.textContent = text;
  return node;
}

function say(text) {
  $("aviso-panel").textContent = text;
}

async function devices() {
  let red = await invoke("equipos_hub");
  if (red === null && !tried) {
    tried = true;
    if (await invoke("entrar_guardada")) red = await invoke("equipos_hub");
  }
  if (red !== null) tried = false;
  return red && red.equipos;
}

async function refresh() {
  if (document.hidden) return;
  try {
    const state = await invoke("estado");
    lang = state.idioma;
    const dark = state.tema === "dark" || (state.tema === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches);
    document.documentElement.setAttribute("data-theme", dark ? "dark" : "light");
    document.documentElement.lang = lang === "es" ? "es-ES" : "en";
    for (const node of document.querySelectorAll("[data-i18n]")) node.textContent = t(node.dataset.i18n);

    const running = await invoke("transferencias");
    const box = $("transferencias");
    box.textContent = "";
    for (const p of running) {
      const bar = element("progress");
      bar.max = 1;
      bar.value = p.total ? Math.min(1, p.hecho / p.total) : 0;
      bar.setAttribute("aria-label", clean(p.nombre));
      box.appendChild(element("p", "ayuda", clean(p.nombre) + " · " + Math.floor(bar.value * 100) + " %"));
      box.appendChild(bar);
    }
    if (!running.length) box.appendChild(element("p", "ayuda", t("panelIdle")));

    const found = await devices().catch(() => null);
    const waiting = await invoke("en_espera");
    $("sin-sesion").hidden = Boolean(found);
    // Redibujar solo si algo cambia: si no, un clic o un arrastre caerían en algo recién sustituido.
    const signature = JSON.stringify([lang, found && found.map((d) => [d.nombre, d.conectado]), waiting]);
    if (signature === painted) return;
    painted = signature;
    const list = $("equipos");
    list.textContent = "";
    for (const d of found || []) {
      const li = element("li", "", d.conectado ? clean(d.nombre) : t("deviceWaits", { name: clean(d.nombre) }));
      li.dataset.equipo = d.nombre;
      list.appendChild(li);
    }
    const queue = $("cola");
    queue.textContent = "";
    for (const item of waiting) {
      const li = element("li");
      const state_ = t(item.state === "failed" ? "queueFailed" : item.state === "sending" ? "queueSending" : "queueWaiting");
      li.appendChild(element("span", "texto", clean(item.name) + " → " + clean(item.device) + " · " + state_));
      const cancel = element("button", "plano", t("cancel"));
      cancel.addEventListener("click", () =>
        invoke("cancelar_espera", { id: item.id }).then(refresh).catch((e) => say(String(e))));
      li.appendChild(cancel);
      queue.appendChild(li);
    }
  } catch (e) {
    say(String(e));
  }
}

function target(x, y) {
  const el = document.elementFromPoint(x, y);
  return el && el.closest("[data-equipo], #zona-compartir");
}

window.__TAURI__.event.listen("arrastre-panel", async (event) => {
  const p = event.payload;
  for (const node of document.querySelectorAll(".suelta-si")) node.classList.remove("suelta-si");
  if (p.fase === "sale") return;
  const node = target(p.x, p.y);
  if (p.fase !== "suelta") {
    if (node) node.classList.add("suelta-si");
    return;
  }
  if (!node) return say(t("dropNowhere"));
  try {
    if (node.id === "zona-compartir") {
      say(await invoke("anadir_soltado"));
    } else {
      // El avance se ve en la lista de arriba; el canal solo lo pide la orden.
      const progreso = new window.__TAURI__.core.Channel();
      const id = ++lastId;
      const r = await invoke("enviar_soltado", { equipo: node.dataset.equipo, id, progreso });
      const counts = { done: r.hechos, skipped: r.saltados, failed: r.fallidos };
      let text = r.en_espera ? t("queuedSummary", { n: r.en_espera }) : t("sentSummary", counts);
      if (r.en_espera && (r.saltados || r.fallidos)) text += " " + t("sentSummary", counts);
      if (r.cancelado) text = t("cancelled") + " " + text;
      if (r.error) text += " " + clean(r.error);
      say(text);
    }
  } catch (e) {
    say(String(e));
  }
  refresh();
});

$("abrir").addEventListener("click", () => invoke("abrir_principal"));
refresh();
setInterval(refresh, 1000);
