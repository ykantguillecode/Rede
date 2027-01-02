"use strict";
// Todo texto que venga de fuera (nombres de la red, errores) se pone con textContent.
const invoke = window.__TAURI__.core.invoke;
const $ = (id) => document.getElementById(id);
let last = "";
let state = null;
let openedPairing = false;
let vista = null;
// El asistente del primer arranque: en qué paso está (null: no está) y por qué camino va.
let paso = null;
let camino = "primero";
let lang = "en";
let theme = "system";
const darkSystem = window.matchMedia("(prefers-color-scheme: dark)");

function t(key, values) {
  let text = window.TEXTS[lang][key];
  for (const name in values || {}) text = text.replace("{" + name + "}", () => values[name]);
  return text;
}

function paintTheme() {
  const dark = theme === "dark" || (theme === "system" && darkSystem.matches);
  document.documentElement.setAttribute("data-theme", dark ? "dark" : "light");
}

function translate() {
  document.documentElement.lang = lang === "es" ? "es-ES" : "en";
  for (const node of document.querySelectorAll("[data-i18n]")) node.textContent = t(node.dataset.i18n);
  for (const node of document.querySelectorAll("[data-i18n-label]")) {
    node.setAttribute("aria-label", t(node.dataset.i18nLabel));
    node.setAttribute("title", t(node.dataset.i18nLabel));
  }
}

function say(text, isError) {
  if (!text) $("mostrar").hidden = true;
  const box = $("aviso");
  $("aviso-texto").textContent = text;
  box.className = !text ? "vacio" : isError ? "error" : "";
  $("aviso-cerrar").hidden = !text;
}

// Ejecuta una orden, enseña lo que pase y refresca. `button` se bloquea mientras tanto.
async function act(button, busy, work) {
  button.disabled = true;
  say(busy);
  try {
    say((await work()) || "");
  } catch (e) {
    say(String(e), true);
  }
  button.disabled = false;
  last = "";
  await refresh();
}

function element(tag, className, text) {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text) node.textContent = text;
  return node;
}

// Lo que no tiene vuelta atrás pide un segundo clic.
function confirmButton(label, ask, run) {
  const button = element("button", "peligro", label);
  let timer = null;
  button.addEventListener("click", () => {
    if (timer === null) {
      button.textContent = ask;
      button.className = "confirmar";
      timer = setTimeout(() => {
        button.textContent = label;
        button.className = "peligro";
        timer = null;
      }, 4000);
      return;
    }
    clearTimeout(timer);
    run(button);
  });
  return button;
}

function list(id, items, empty, row) {
  const ul = $(id);
  ul.textContent = "";
  for (const item of items) {
    const [title, detail, button] = row(item);
    const li = element("li");
    const text = element("span", "texto", title);
    if (detail) text.appendChild(element("span", "detalle", detail));
    li.appendChild(text);
    if (button) li.appendChild(button);
    ul.appendChild(li);
  }
  if (!items.length) ul.appendChild(element("li", "vacio", empty));
}

function status(id, role) {
  const node = $(id);
  let text = t("off");
  let kind = "";
  if (role.instalado && role.en_marcha === false) {
    text = t("stopped");
    kind = "fallo";
  } else if (role.instalado) {
    text = role.en_marcha === null
      ? t("onUnknown")
      : t("onRunning");
    kind = "activo";
  }
  node.textContent = text;
  node.className = "estado " + kind;
}

function toggle(id, role, what) {
  const button = $(id);
  button.textContent = t(role.instalado ? "turnOff" : "turnOn");
  button.setAttribute("aria-label", button.textContent + " " + what);
}

function summary(s) {
  if (s.agente.instalado) return t(s.hub.instalado ? "summaryBoth" : "summaryAgent");
  return t(s.hub.instalado ? "summaryHub" : "summaryNone");
}

const VIEWS = { archivos: "explorador", mapa: "mapa-vista", equipo: "principal", hub: "hub", ajustes: "ajustes" };

function showView(s) {
  if (s.primera_vez && paso === null) paso = "bienvenida";
  const first = paso !== null;
  // Al entrar se abre el explorador si hay hub que explorar; si no, lo que falta por hacer.
  if (!first && vista === null) vista = s.hub_emparejado || s.hub.instalado ? "archivos" : "equipo";
  document.body.className = first ? "primera" : "";
  $("inicio").hidden = !first;
  for (const name of ["barra", "lateral", "pie"]) $(name).hidden = first;
  for (const name in VIEWS) $(VIEWS[name]).hidden = first || vista !== name;
  for (const button of document.querySelectorAll("#barra button"))
    button.setAttribute("aria-pressed", String(button.dataset.vista === vista));
  $("nav-hub").hidden = s.windows;
  if (first) paintWizard(s);
}

// Pasos de cada camino. En Windows no hay hub: solo se puede conectar.
function steps() {
  if (state.windows) return ["bienvenida", "conectar", "carpetas", "bandeja", "listo"];
  if (camino === "hub") return ["bienvenida", "tipo", "clave", "listo"];
  return ["bienvenida", "tipo", camino === "conectar" ? "conectar" : "clave", "carpetas", "bandeja", "listo"];
}

function goStep(name) {
  paso = name;
  say("");
  showView(state);
  const title = document.querySelector("#inicio [data-paso='" + name + "'] h2");
  if (title) title.focus();
}

const nextStep = () => goStep(steps()[steps().indexOf(paso) + 1]);

function paintWizard(s) {
  for (const section of document.querySelectorAll("#inicio [data-paso]")) section.hidden = section.dataset.paso !== paso;
  $("paso-n").textContent = t("stepOf", { n: steps().indexOf(paso) + 1, total: steps().length });
  // Una vez hecho lo importante ya no hay nada que saltarse.
  $("saltar").hidden = !s.primera_vez;
  for (const input of document.querySelectorAll("input[name=idioma-inicio]")) input.checked = input.value === lang;
  list("carpetas-inicio", s.carpetas, t("wizNoFolders"), ([name, path]) => [name, path]);
  $("bandeja-inicio").textContent = s.bandeja ? t("receivingIn", { path: s.bandeja }) : t("receiveHint");
  $("listo-hub").hidden = camino === "conectar";
}

async function finishWizard() {
  paso = null;
  vista = null;
  say("");
  last = "";
  await refresh();
  showView(state);
}

function go(name) {
  vista = name;
  showView(state);
  if (name === "archivos" || name === "mapa") explore();
  if (name === "ajustes") {
    loadTailscale();
    loadIntegrations();
  }
}

function render(s) {
  lang = s.idioma;
  theme = s.tema;
  paintTheme();
  translate();
  document.documentElement.classList.toggle("mac", s.mac === true);
  showView(s);
  $("aj-hub").hidden = !s.hub.instalado;
  for (const input of document.querySelectorAll("#ajustes input"))
    input.checked = input.id === "trozos" ? s.trozos : input.value === (input.name === "idioma" ? lang : theme);
  $("resumen").removeAttribute("data-i18n");
  $("resumen").textContent = summary(s);
  status("pie-agente", s.agente);
  status("pie-hub", s.hub);
  $("pie-hub-caja").hidden = s.windows;
  paintTree();

  list("carpetas", s.carpetas, t("noFolders"), ([name, path]) => [
    name,
    path,
    confirmButton(t("stopSharing"), t("confirm"), (b) =>
      act(b, "", () => invoke("quitar_carpeta", { nombre: name }))),
  ]);

  list("maletines", s.maletines, t("bcNone"), (m) => {
    const look = element("button", "", t("bcUpdate"));
    look.addEventListener("click", () => act(look, t("bcLooking"), () => lookAt(m.id)));
    const remove = confirmButton(t("bcRemove"), t("confirm"), (b) =>
      act(b, "", () => invoke("maletin_quitar", { id: m.id })));
    const buttons = element("span");
    buttons.appendChild(look);
    buttons.appendChild(remove);
    return [m.ruta, t(m.original ? "bcOriginal" : "bcCopy", { device: m.equipo }), buttons];
  });

  status("agente-estado", s.agente);
  $("bandeja-boton").textContent = t(s.bandeja ? "turnOff" : "turnOn");
  $("bandeja-boton").setAttribute("aria-label", t(s.bandeja ? "turnOff" : "turnOn") + " " + t("receive"));
  $("bandeja-estado").textContent = s.bandeja ? t("receivingIn", { path: s.bandeja }) : t("receiveHint");
  $("bandeja-abrir").hidden = !s.bandeja;
  $("indice-boton").textContent = t(s.indice ? "turnOff" : "turnOn");
  $("indice-boton").setAttribute("aria-label", t(s.indice ? "turnOff" : "turnOn") + " " + t("indexTitle"));
  toggle("agente-boton", s.agente, t("theConnection"));
  $("agente-boton").disabled = !s.hub_emparejado && !s.agente.instalado;
  const detail = s.hub_emparejado
    ? t("pairedWith", { hub: s.hub_emparejado })
    : t("pairFirst");
  const note = s.agente.instalado && s.mensaje_agente
    ? " " + t("lastNotice", { text: s.mensaje_agente })
    : "";
  $("agente-detalle").textContent = detail + note;
  // Sin emparejar, el formulario aparece abierto (una vez: se puede cerrar).
  if (!openedPairing) {
    $("emparejar-caja").open = !s.hub_emparejado;
    openedPairing = true;
  }

  status("hub-estado", s.hub);
  toggle("hub-boton", s.hub, t("theHub"));
  $("hub-boton").disabled = false;
  $("hub-panel").hidden = !s.hub.instalado;
  // Con el hub puesto, la casilla dice cómo está de verdad.
  if (s.hub.instalado && !s.windows) $("red").checked = s.red;
  // Tailscale reparte direcciones 100.64.0.0/10: son las que sirven fuera de casa.
  const tailscale = /\/\/100\.(6[4-9]|[7-9]\d|1[01]\d|12[0-7])\./;
  list("direcciones", s.direcciones, t("noNetwork"), (url) => [
    url,
    t(url.includes("//localhost:") ? "onThisDevice" : tailscale.test(url) ? "fromOutside" : "onOthers"),
  ]);
  list("equipos", s.equipos, t("noDevices"), (name) => [
    name,
    "",
    confirmButton(t("forget"), t("confirm"), (b) => act(b, "", () => invoke("olvidar", { nombre: name }))),
  ]);
}

async function refresh() {
  // Escondida en la bandeja no hay nada que pintar (y en la Pi cada consulta cuesta).
  if (document.hidden) return;
  paintQueue();
  paintRequest();
  try {
    const s = await invoke("estado");
    const text = JSON.stringify(s);
    // Redibujar solo si algo cambia: si no, un clic podría caer en un botón recién sustituido.
    if (text !== last) {
      last = text;
      const first = state === null;
      state = s;
      render(s);
      explore();
    }
  } catch (e) {
    paintTheme(); // para que se vea el error
    $("resumen").textContent = t("cannotRead");
    say(String(e), true);
  }
}

$("aviso-cerrar").addEventListener("click", () => say(""));

for (const input of document.querySelectorAll("input[name=idioma-inicio]")) {
  input.addEventListener("change", () => act(input, "", () => invoke("ajustes", { idioma: input.value, tema: theme })));
}
$("empezar").addEventListener("click", () => {
  if (state.windows) camino = "conectar";
  nextStep();
});
for (const option of document.querySelectorAll("#inicio .opcion")) {
  option.addEventListener("click", () => {
    camino = option.dataset.tipo;
    nextStep();
  });
}
for (const button of document.querySelectorAll("#inicio .atras"))
  button.addEventListener("click", () => goStep(steps()[steps().indexOf(paso) - 1]));
for (const button of document.querySelectorAll("#inicio .siguiente")) button.addEventListener("click", nextStep);
$("saltar").addEventListener("click", (e) =>
  act(e.target, t("preparing"), async () => {
    await invoke("elegir", { hub: false, agente: true });
    paso = null;
    vista = null;
  }));
$("ver-clave").addEventListener("change", (e) => {
  for (const id of ["f-primera", "f-repetida"]) $(id).type = e.target.checked ? "text" : "password";
});

// Hace `work` desde un formulario del asistente y, si sale bien, pasa al paso siguiente. Si falla,
// se queda en el paso con el aviso.
async function stepForm(form, busy, work) {
  const button = form.querySelector("button[type=submit]");
  button.disabled = true;
  say(busy);
  try {
    await work();
    form.reset();
    last = "";
    await refresh();
    nextStep();
  } catch (e) {
    say(String(e), true);
  }
  button.disabled = false;
}

// Entrar de paso ahorra volver a teclear la contraseña. Si falla, ya saldrá el formulario normal.
const signIn = (clave, recordar) => invoke("entrar", { clave, recordar }).catch(() => {});

$("nueva-clave").addEventListener("submit", (e) => {
  e.preventDefault();
  const clave = $("f-primera").value;
  if (clave !== $("f-repetida").value) return say(t("wizMismatch"), true);
  const recordar = $("recordar-inicio").checked;
  stepForm(e.target, t("preparing"), async () => {
    await invoke("elegir", { hub: true, agente: camino !== "hub", clave });
    await signIn(clave, recordar);
  });
});

$("conectar-inicio").addEventListener("submit", (e) => {
  e.preventDefault();
  const form = e.target;
  const data = {};
  for (const name of ["codigo", "clave", "direccion", "nombre"]) data[name] = form.elements[name].value;
  const recordar = form.elements.recordar.checked;
  stepForm(form, t("pairing"), async () => {
    // Primero emparejar: si el código falla, el asistente sigue aquí, también al reabrir la app.
    await invoke("emparejar", data);
    await invoke("elegir", { hub: false, agente: true });
    await signIn(data.clave, recordar);
  });
});

$("buscar-inicio").addEventListener("click", (e) =>
  act(e.target, t("searching"), async () => {
    const hubs = await invoke("buscar");
    list("hubs-inicio", hubs, t("noHubs"), ([name, address]) => {
      const use = element("button", "", t("wizUse"));
      use.type = "button";
      use.addEventListener("click", () => { $("i-direccion").value = address; });
      return [clean(name), address, use];
    });
    return t("foundNotTrusted");
  }));

$("anadir-inicio").addEventListener("click", (e) =>
  act(e.target, "", () => invoke("anadir_carpeta")));
$("bandeja-elegir").addEventListener("click", (e) =>
  act(e.target, "", () => invoke("bandeja", { encender: true })));
$("invitar-inicio").addEventListener("click", (e) =>
  act(e.target, "", async () => {
    $("codigo-inicio").textContent = await invoke("invitar");
    $("codigo-inicio").hidden = false;
  }));
$("terminar").addEventListener("click", finishWizard);

$("anadir").addEventListener("click", (e) =>
  act(e.target, "", () => invoke("anadir_carpeta")));

for (const [button, rol] of [["agente-boton", "agent"], ["hub-boton", "hub"]]) {
  $(button).addEventListener("click", (e) => {
    const role = rol === "agent" ? state.agente : state.hub;
    const encender = !role.instalado;
    act(e.target, t(encender ? "turningOn" : "turningOff"), () =>
      invoke("activar", { rol: rol, encender: encender, red: $("red").checked }));
  });
}

$("red").addEventListener("change", (e) => {
  if (!state.hub.instalado) return;
  const red = e.target.checked;
  act(e.target, t("changing"), async () => {
    try {
      await invoke("activar", { rol: "hub", encender: true, red: red });
    } catch (error) {
      e.target.checked = !red;
      throw error;
    }
  });
});

$("emparejar").addEventListener("submit", (e) => {
  e.preventDefault();
  const form = e.target;
  const data = {};
  for (const name of ["codigo", "clave", "direccion", "nombre"]) data[name] = form.elements[name].value;
  act(form.querySelector("button"), t("pairing"), async () => {
    const name = await invoke("emparejar", data);
    form.reset();
    $("emparejar-caja").open = false;
    return t("pairedAs", { name: name });
  });
});

$("buscar").addEventListener("click", (e) =>
  act(e.target, t("searching"), async () => {
    const hubs = await invoke("buscar");
    list("hubs", hubs, t("noHubs"),
      ([name, address]) => [name, address]);
    return t("foundNotTrusted");
  }));

$("contrasena").addEventListener("submit", (e) => {
  e.preventDefault();
  const form = e.target;
  act(form.querySelector("button"), t("saving"), async () => {
    await invoke("contrasena", { texto: form.elements.texto.value });
    form.reset();
    return t("passwordSaved");
  });
});

$("invitar").addEventListener("click", (e) =>
  act(e.target, "", async () => {
    $("codigo").textContent = await invoke("invitar");
    $("invitacion").hidden = false;
  }));

// Sin la API del portapapeles (WebKit antiguo), se copia la selección.
$("copiar").addEventListener("click", () => {
  const range = document.createRange();
  range.selectNodeContents($("codigo"));
  window.getSelection().removeAllRanges();
  window.getSelection().addRange(range);
  say(document.execCommand("copy") ? t("copied") : "");
});

$("archivos").addEventListener("click", (e) =>
  act(e.target, "", () => invoke("abrir_archivos")));

$("aqui").addEventListener("click", (e) =>
  act(e.target, t("pairing"), async () => {
    const name = await invoke("emparejar_aqui");
    // El código que hubiera en pantalla ya no vale.
    $("invitacion").hidden = true;
    return t("pairedAs", { name: name });
  }));

// ---- Explorador de archivos ----

let devices = null; // null: sin sesión
let hubInfo = null; // el monitor del hub (null si es anterior a la 0.6.0)
let paintedNode = "";
let at = { equipo: null, carpeta: null, ruta: "" };
let painted = "";
let visit = 0;

// Los nombres vienen de otros equipos: fuera las letras que dan la vuelta al texto.
const clean = (name) => name.replace(/[\u200e\u200f\u202a-\u202e\u2066-\u2069]/g, "");

function bytes(n) {
  const units = ["B", "KB", "MB", "GB", "TB"];
  let i = 0;
  while (n >= 1024 && i < units.length - 1) {
    n /= 1024;
    i++;
  }
  const decimals = i >= 3 ? 2 : i === 2 || (i && n < 10) ? 1 : 0;
  return n.toLocaleString(lang, { maximumFractionDigits: decimals }) + " " + units[i];
}

function filesCount(n) {
  return t(n === 1 ? "oneFile" : "manyFiles", { n: n });
}

function move(equipo, carpeta, ruta) {
  at = { equipo: equipo, carpeta: carpeta || null, ruta: ruta || "" };
  if (vista !== "archivos") {
    vista = "archivos";
    showView(state);
  }
  paintTree();
  explore();
}

function paintTree() {
  const ul = $("arbol");
  const focused = document.activeElement && document.activeElement.dataset.key;
  ul.textContent = "";
  const signed = devices !== null;
  const items = signed ? devices : (state ? state.equipos.map((name) => ({ nombre: name })) : []);
  for (const device of items) {
    const li = element("li");
    li.dataset.equipo = device.nombre;
    const row = element(signed ? "button" : "p", "");
    // Sin sesión no se sabe quién está encendido: sin punto.
    if (signed) row.appendChild(element("span", "punto" + (device.conectado ? " activo" : "")));
    row.appendChild(element("span", "nombre", clean(device.nombre)));
    if (signed) {
      row.appendChild(element("span", "cuenta", t(device.conectado ? "online" : "offline")));
      row.dataset.key = device.nombre;
      row.setAttribute("aria-current", String(at.equipo === device.nombre && !at.carpeta));
      row.addEventListener("click", () => move(device.nombre));
    }
    li.appendChild(row);
    const shares = element("ul");
    for (const share in device.carpetas || {}) {
      const button = element("button");
      button.appendChild(element("span", "nombre", clean(share)));
      button.appendChild(element("span", "cuenta", String(device.carpetas[share])));
      button.dataset.key = device.nombre + "/" + share;
      button.setAttribute("aria-current", String(at.equipo === device.nombre && at.carpeta === share));
      button.addEventListener("click", () => move(device.nombre, share));
      const item = element("li");
      item.appendChild(button);
      shares.appendChild(item);
    }
    li.appendChild(shares);
    ul.appendChild(li);
    if (focused) for (const b of li.querySelectorAll("button")) if (b.dataset.key === focused) b.focus();
  }
  $("arbol-nota").textContent = signed
    ? (devices.length ? "" : t("noDevices"))
    : t("signInToSee");
  $("actualizar").hidden = !signed;
}

function crumbs() {
  const parts = [[t("devicesTitle"), null, null, ""]];
  if (at.equipo) parts.push([clean(at.equipo), at.equipo, null, ""]);
  if (at.carpeta) parts.push([clean(at.carpeta), at.equipo, at.carpeta, ""]);
  const folders = at.ruta ? at.ruta.split("/") : [];
  folders.forEach((name, i) =>
    parts.push([clean(name), at.equipo, at.carpeta, folders.slice(0, i + 1).join("/")]));
  const ol = $("migas");
  ol.textContent = "";
  for (const [label, equipo, carpeta, ruta] of parts) {
    const button = element("button", "", label);
    button.addEventListener("click", () => move(equipo, carpeta, ruta));
    const li = element("li");
    li.appendChild(button);
    ol.appendChild(li);
  }
}

// ---- Panel de transferencias ----

let lastTransfer = 0;

function duration(seconds) {
  const s = Math.max(1, Math.round(seconds));
  if (s < 60) return s + " s";
  if (s < 3600) return Math.floor(s / 60) + " min " + (s % 60) + " s";
  return Math.floor(s / 3600) + " h " + Math.floor((s % 3600) / 60) + " min";
}

// Una fila del panel. Devuelve cómo actualizarla y cómo darla por terminada.
function transferRow(id, title) {
  const row = element("div", "traslado");
  const head = element("div", "cabecera");
  const name = element("strong", "", title);
  const buttons = element("span");
  const cancel = element("button", "plano", t("cancel"));
  cancel.addEventListener("click", () => invoke("cancelar", { id }));
  buttons.appendChild(cancel);
  head.appendChild(name);
  head.appendChild(buttons);
  const bar = element("progress");
  bar.max = 1;
  bar.setAttribute("aria-label", title);
  const figures = element("p", "cifras");
  const now = element("p", "ayuda nombre");
  for (const node of [head, bar, figures, now]) row.appendChild(node);
  $("traslados").appendChild(row);
  $("traslados").hidden = false;
  // (cuándo, bytes por la red) de los últimos segundos: la velocidad sale de aquí.
  const samples = [];
  return {
    update(p) {
      const time = Date.now() / 1000;
      samples.push([time, p.movido]);
      while (samples.length > 2 && time - samples[0][0] > 3) samples.shift();
      const span = time - samples[0][0];
      const speed = span >= 1 ? (p.movido - samples[0][1]) / span : 0;
      bar.value = p.total ? Math.min(1, p.hecho / p.total) : 0;
      const parts = [
        Math.floor(bar.value * 100) + " %",
        t("progressBytes", { done: bytes(p.hecho), total: bytes(p.total) }),
      ];
      if (p.archivos > 1) parts.push(t("filesDone", { n: p.n, total: p.archivos }));
      if (speed > 0) {
        parts.push(bytes(speed) + "/s");
        parts.push(t("eta", { time: duration((p.total - p.hecho) / speed) }));
      } else if (span < 1) parts.push(t("calculating"));
      parts.push(t(p.conexiones === 1 ? "oneStream" : "manyStreams", { n: p.conexiones }));
      if (p.directas) parts.push(t("directN", { n: p.directas }));
      figures.textContent = parts.join(" · ");
      figures.title = t("streamsHint");
      now.textContent = clean(p.nombre);
    },
    end(text, failed, showFolder) {
      row.setAttribute("role", "status");
      row.classList.toggle("error", failed);
      bar.hidden = true;
      now.hidden = true;
      figures.textContent = text;
      buttons.textContent = "";
      if (showFolder) {
        const show = element("button", "plano", t("showInFolder"));
        show.addEventListener("click", () => act(show, "", () => invoke("mostrar_descarga", { id })));
        buttons.appendChild(show);
      }
      const close = element("button", "plano", t("close"));
      close.addEventListener("click", () => {
        row.remove();
        $("traslados").hidden = !$("traslados").firstChild;
      });
      buttons.appendChild(close);
    },
  };
}

// Lo que espera a que su destino pueda recibirlo, al final del panel de transferencias.
let queuePainted = "";

async function paintQueue() {
  const items = await invoke("en_espera").catch(() => []);
  const signature = JSON.stringify([lang, items]);
  if (signature === queuePainted) return;
  queuePainted = signature;
  for (const row of document.querySelectorAll("#traslados .espera")) row.remove();
  for (const item of items) {
    const row = element("div", "traslado espera");
    const head = element("div", "cabecera");
    head.appendChild(element("strong", "", clean(item.name) + " → " + clean(item.device)));
    const cancel = element("button", "plano", t("cancel"));
    cancel.addEventListener("click", () => act(cancel, "", async () => {
      await invoke("cancelar_espera", { id: item.id });
      await paintQueue();
    }));
    head.appendChild(cancel);
    const state = t(item.state === "failed" ? "queueFailed" : item.state === "sending" ? "queueSending" : "queueWaiting");
    row.appendChild(head);
    row.appendChild(element("p", "cifras", item.error ? state + " · " + clean(item.error) : state));
    $("traslados").appendChild(row);
  }
  $("traslados").hidden = !$("traslados").firstChild;
}

// Lanza `command` y lo enseña en el panel. La fila sale con el primer aviso: si se cancela al
// elegir archivos o carpeta, no hay fila. `ending` dice qué poner al acabar.
async function transfer(title, command, args, ending, folder) {
  const id = ++lastTransfer;
  const progress = new window.__TAURI__.core.Channel();
  let row = null;
  let over = false;
  progress.onmessage = (p) => {
    if (over) return;
    if (!row) row = transferRow(id, title);
    row.update(p);
  };
  try {
    const r = await invoke(command, Object.assign({ id, progreso: progress }, args));
    over = true;
    if (!r) return;
    if (!row) row = transferRow(id, title);
    let text = r.cancelado ? t("cancelled") : ending(r);
    if (r.en_espera) paintQueue();
    if (r.sin_comprobar) text += " " + t("unverified", { n: r.sin_comprobar });
    if (r.error) text += " " + clean(r.error);
    row.end(text, r.fallidos > 0, folder && r.hechos > 0);
  } catch (e) {
    over = true;
    if (row) row.end(String(e), true, false);
    else say(String(e), true);
  }
}

async function download(button, name, size, args) {
  button.disabled = true;
  await transfer(
    t("downloadingTitle", { name: clean(name) }),
    "descargar",
    Object.assign({ tam: size }, args),
    (r) => (r.fallidos ? "" : t("downloaded", { path: clean(r.carpeta) })),
    true,
  );
  button.disabled = false;
}

// Qué icono lleva un archivo, por su extensión.
function iconFor(name) {
  const ext = (name.split(".").pop() || "").toLowerCase();
  if (/^(jpe?g|png|gif|webp|svg|heic|bmp|tiff?)$/.test(ext)) return "imagen";
  if (/^(mp3|m4a|flac|wav|ogg|opus|aac|mp4|m4v|mkv|mov|webm|avi)$/.test(ext)) return "medio";
  if (/^(zip|rar|7z|tar|gz|bz2|xz|tgz)$/.test(ext)) return "comprimido";
  return "";
}

// El nombre con su icono delante.
function named(kind, node) {
  const box = element("div", "nom");
  box.appendChild(element("span", "ico " + kind));
  box.appendChild(node);
  return box;
}

function tableRow(cells, box) {
  const tr = element("tr");
  const [name, size, date, action] = cells;
  for (const [className, content] of [["sel", box], ["", name], ["num", size], ["fecha", date], ["", action]]) {
    const td = element("td", className);
    if (typeof content === "string") td.textContent = content;
    else if (content) td.appendChild(content);
    tr.appendChild(td);
  }
  return tr;
}

function folderButton(name, equipo, carpeta, ruta) {
  const button = element("button", "carpeta", clean(name));
  button.addEventListener("click", () => move(equipo, carpeta, ruta));
  return button;
}

function fileRow(label, name, size, mtime, args, online, box, onView) {
  const button = element("button", "bajar", t("download"));
  button.setAttribute("aria-label", t("download") + " " + clean(name));
  button.disabled = !online;
  button.addEventListener("click", () => download(button, name, size, args));
  const actions = element("div");
  if (onView && viewKind(name)) {
    const view = element("button", "ver", t("view"));
    view.setAttribute("aria-label", t("view") + " " + clean(name));
    view.disabled = !online;
    view.addEventListener("click", onView);
    actions.appendChild(view);
  }
  actions.appendChild(button);
  const tr = tableRow([label, bytes(size), new Date(mtime * 1000).toLocaleDateString(lang), actions], box);
  tr.lastChild.className = "accion-fila";
  return tr;
}

// Orden de la lista: columna y sentido. Las carpetas siempre van delante.
let sort = { col: "nombre", dir: 1 };
const collate = (a, b) => a.localeCompare(b, lang, { numeric: true, sensitivity: "base" });

// Lo marcado en la carpeta que se está viendo: "d:nombre" o "f:nombre".
const marked = new Set();
let anchor = null;
let markedAt = "";
let unlisted = 0; // lo que hay en la carpeta y no cabe en la lista

function paintSelection() {
  $("subir").hidden = !at.equipo;
  $("seleccion").hidden = !marked.size;
  const boxes = document.querySelectorAll("#filas input[type=checkbox]");
  const all = boxes.length > 0 && marked.size >= boxes.length;
  $("todos").hidden = !boxes.length;
  $("todos").checked = all;
  $("todos").indeterminate = !all && marked.size > 0;
  $("sel-n").textContent = t("selectedN", { n: marked.size + (all ? unlisted : 0) });
  $("bajar-varios").textContent = t("downloadSelected");
  const online = Boolean(devices && devices.some((d) => d.nombre === at.equipo && d.conectado));
  $("bajar-varios").disabled = !online;
  // A quién se le puede pasar lo marcado sin bajarlo aquí.
  const select = $("destino");
  const targets = (devices || []).filter((d) => d.recibe && d.conectado && d.nombre !== at.equipo);
  const chosen = select.value;
  select.textContent = "";
  for (const d of targets) {
    const option = element("option", "", clean(d.nombre));
    option.value = d.nombre;
    select.appendChild(option);
  }
  if (targets.some((d) => d.nombre === chosen)) select.value = chosen;
  select.hidden = $("enviar-marcados").hidden = !targets.length;
  $("enviar-marcados").disabled = !online;
}

function mark(key, name) {
  const box = element("input");
  box.type = "checkbox";
  box.checked = marked.has(key);
  box.setAttribute("aria-label", t("select") + " " + clean(name));
  box.addEventListener("change", () => {
    if (box.checked) marked.add(key);
    else marked.delete(key);
    anchor = key;
    syncMarks();
  });
  return box;
}

const rowList = () => Array.from($("filas").querySelectorAll("tr[data-key]"));

// Una fila de la carpeta: se puede marcar con el ratón, recorrer con el teclado y abrir con doble clic.
function selectable(tr, key, open) {
  tr.dataset.key = key;
  tr.tabIndex = -1;
  tr._abrir = open;
}

// Pone las casillas y el color de las filas como dice `marked`.
function syncMarks() {
  // Lo que ha desaparecido de la lista deja de estar marcado: si no, la casilla de arriba podría
  // creer que está todo marcado y llevarse archivos que nadie ha elegido.
  const shown = new Set(rowList().map((tr) => tr.dataset.key));
  for (const key of Array.from(marked)) if (!shown.has(key)) marked.delete(key);
  for (const tr of rowList()) {
    const on = marked.has(tr.dataset.key);
    tr.classList.toggle("elegida", on);
    const box = tr.querySelector("input[type=checkbox]");
    if (box) box.checked = on;
  }
  const first = rowList()[0];
  if (first && !$("filas").querySelector("tr[tabindex='0']")) first.tabIndex = 0;
  paintSelection();
}

function selectRange(rows, from, to, keep) {
  if (!keep) marked.clear();
  const [a, b] = [Math.min(from, to), Math.max(from, to)];
  for (let i = a; i <= b; i++) marked.add(rows[i].dataset.key);
}

function focusRow(tr) {
  for (const r of rowList()) r.tabIndex = r === tr ? 0 : -1;
  tr.focus();
}

// Un nivel hacia arriba: de la carpeta de dentro a su padre, de ahí a las carpetas del equipo, y a la lista de equipos.
function up() {
  if (at.ruta) move(at.equipo, at.carpeta, at.ruta.split("/").slice(0, -1).join("/"));
  else if (at.carpeta) move(at.equipo);
  else if (at.equipo) move(null);
}

$("subir").addEventListener("click", up);
document.addEventListener("keydown", (e) => {
  const typing = e.target.closest && e.target.closest("input, textarea");
  if (vista === "archivos" && !typing && (e.key === "Backspace" || (e.altKey && e.key === "ArrowUp"))) {
    e.preventDefault();
    up();
  }
});

$("filas").addEventListener("click", (e) => {
  const tr = e.target.closest("tr[data-key]");
  if (!tr || e.target.closest("button, input, a")) return;
  const rows = rowList();
  const at_ = rows.indexOf(tr);
  if (e.shiftKey && anchor && rows.some((r) => r.dataset.key === anchor)) {
    selectRange(rows, rows.findIndex((r) => r.dataset.key === anchor), at_, e.ctrlKey || e.metaKey);
  } else {
    if (e.ctrlKey || e.metaKey) {
      if (marked.has(tr.dataset.key)) marked.delete(tr.dataset.key);
      else marked.add(tr.dataset.key);
    } else {
      marked.clear();
      marked.add(tr.dataset.key);
    }
    anchor = tr.dataset.key;
  }
  focusRow(tr);
  syncMarks();
});

$("filas").addEventListener("dblclick", (e) => {
  const tr = e.target.closest("tr[data-key]");
  if (tr && tr._abrir && !e.target.closest("button, input")) tr._abrir();
});

$("filas").addEventListener("keydown", (e) => {
  const rows = rowList();
  const tr = e.target.closest("tr[data-key]");
  const onControl = e.target.closest("input, button");
  if (!rows.length) return;
  const i = tr ? rows.indexOf(tr) : -1;
  if (e.key === "ArrowDown" || e.key === "ArrowUp") {
    e.preventDefault();
    const j = Math.max(0, Math.min(rows.length - 1, i + (e.key === "ArrowDown" ? 1 : -1)));
    if (e.shiftKey && anchor) {
      selectRange(rows, Math.max(0, rows.findIndex((r) => r.dataset.key === anchor)), j, false);
    } else if (!e.ctrlKey && !e.metaKey) {
      marked.clear();
      marked.add(rows[j].dataset.key);
      anchor = rows[j].dataset.key;
    }
    focusRow(rows[j]);
    syncMarks();
  } else if (e.key === "Enter" && tr && tr._abrir && !onControl) {
    tr._abrir();
  } else if (e.key === " " && tr && !onControl) {
    e.preventDefault();
    if (marked.has(tr.dataset.key)) marked.delete(tr.dataset.key);
    else marked.add(tr.dataset.key);
    anchor = tr.dataset.key;
    syncMarks();
  } else if ((e.key === "a" || e.key === "A") && (e.ctrlKey || e.metaKey) && !onControl) {
    e.preventDefault();
    selectRange(rows, 0, rows.length - 1, false);
    syncMarks();
  }
});

for (const th of document.querySelectorAll("th[data-col]")) {
  th.querySelector("button").addEventListener("click", () => {
    sort = sort.col === th.dataset.col ? { col: sort.col, dir: -sort.dir } : { col: th.dataset.col, dir: 1 };
    painted = "";
    explore();
  });
}

function paintRows(listing) {
  const rows = $("filas");
  rows.textContent = "";
  unlisted = (listing && listing.resto) || 0;
  let note = "";
  if (listing && listing.lista) {
    const base = (r) => r.slice(r.lastIndexOf("/") + 1);
    const hits = listing.ordenado ? listing.lista : listing.lista.slice().sort((a, b) => sort.dir * (sort.col === "tamano" ? a[3] - b[3] : sort.col === "fecha" ? a[4] - b[4] : collate(base(a[2]), base(b[2]))));
    for (const [equipo, carpeta, ruta, size, mtime] of hits) {
      const slash = ruta.lastIndexOf("/");
      const name = ruta.slice(slash + 1);
      const where = element("button", "carpeta donde", [equipo, carpeta, ruta.slice(0, Math.max(slash, 0))].filter(Boolean).map(clean).join(" / "));
      where.addEventListener("click", () => {
        $("q").value = "";
        move(equipo, carpeta, ruta.slice(0, Math.max(slash, 0)));
      });
      const label = named(iconFor(name), element("div"));
      label.lastChild.appendChild(element("span", "nombre", clean(name)));
      label.lastChild.appendChild(where);
      const online = devices.some((d) => d.nombre === equipo && d.conectado);
      const item = { name, size, args: { equipo, carpeta, ruta } };
      rows.appendChild(fileRow(label, name, size, mtime, item.args, online, null, () => openViewer([item], 0)));
    }
    if (listing.total > listing.lista.length) note = t("narrow", { n: listing.total - listing.lista.length });
    else if (!listing.total) note = t("noHits");
    if (listing.sin_mirar && listing.sin_mirar.length)
      note += " " + t("notSearched", { names: listing.sin_mirar.map(clean).join(", ") });
  } else if (!at.equipo) {
    for (const d of devices)
    {
      const tr = tableRow([named("carpeta", folderButton(d.nombre, d.nombre)), t(d.conectado ? "online" : "offline"),
        d.visto && !d.conectado ? new Date(d.visto * 1000).toLocaleDateString(lang) : "", null]);
      tr.dataset.equipo = d.nombre;
      rows.appendChild(tr);
    }
    if (!devices.length) note = t("noDevices");
  } else if (!at.carpeta) {
    const device = devices.filter((d) => d.nombre === at.equipo)[0];
    const shares = device ? Object.keys(device.carpetas) : [];
    for (const share of shares)
      rows.appendChild(tableRow([named("carpeta", folderButton(share, at.equipo, share)), filesCount(device.carpetas[share]), "", null]));
    if (!shares.length) note = t("noShares");
  } else {
    const device = devices.filter((d) => d.nombre === at.equipo)[0];
    const prefix = at.ruta ? at.ruta + "/" : "";
    const folders = listing.carpetas.slice().sort((a, b) => sort.dir * (sort.col === "tamano" ? a[1] - b[1] : collate(a[0], b[0])) || collate(a[0], b[0]));
    for (const [name, count] of folders) {
      const tr = tableRow([named("carpeta", folderButton(name, at.equipo, at.carpeta, prefix + name)), filesCount(count), "", null], mark("d:" + name, name));
      selectable(tr, "d:" + name, () => move(at.equipo, at.carpeta, prefix + name));
      rows.appendChild(tr);
    }
    const files = listing.archivos.slice().sort((a, b) => sort.dir * (sort.col === "tamano" ? a[1] - b[1] : sort.col === "fecha" ? a[2] - b[2] : collate(a[0], b[0])) || collate(a[0], b[0]));
    const online = Boolean(device && device.conectado);
    // Lo que se puede ver, en el orden en que se muestra: el visor pasa de uno a otro con las flechas.
    const viewable = files
      .filter(([name]) => viewKind(name))
      .map(([name, size]) => ({ name, size, args: { equipo: at.equipo, carpeta: at.carpeta, ruta: prefix + name } }));
    for (const [name, size, mtime] of files) {
      const args = { equipo: at.equipo, carpeta: at.carpeta, ruta: prefix + name };
      const label = named(iconFor(name), element("span", "nombre", clean(name)));
      const show = () => openViewer(viewable, viewable.findIndex((v) => v.name === name));
      const tr = fileRow(label, name, size, mtime, args, online, mark("f:" + name, name), show);
      selectable(tr, "f:" + name, () => {
        if (viewKind(name) && online) return show();
        const b = tr.querySelector("button.bajar");
        if (b && !b.disabled) b.click();
      });
      rows.appendChild(tr);
    }
    syncMarks();
    if (listing.resto) note = t("andMore", { n: listing.resto });
    else if (!rows.firstChild) note = t("emptyFolder");
    if (device && !device.conectado) note = t("deviceOff") + " " + note;
  }
  $("nota").textContent = note;
  for (const th of document.querySelectorAll("th[data-col]"))
    th.setAttribute("aria-sort", th.dataset.col === sort.col ? (sort.dir > 0 ? "ascending" : "descending") : "none");
}

// Buscar dentro pregunta a todos los equipos: el reloj de `explore` no lo repite cada 5 s.
let contents = null;
async function searchContents(texto) {
  if (!contents || contents.texto !== texto || Date.now() - contents.at > 30000) {
    const listing = await invoke("buscar_contenido", { texto });
    contents = { texto, listing, at: Date.now() };
  }
  return contents.listing;
}
$("en-contenido").addEventListener("change", () => { painted = ""; explore(); });

let tried = false;
let picked = null; // equipo elegido en el esquema de la red ("#hub" para el hub)

// Pide lo que se está mirando y redibuja solo si cambió, para no perder el foco ni un clic.
async function explore() {
  if (!state || document.hidden) return;
  const mine = ++visit;
  try {
    // Sin hub (primera vez, o sin emparejar) no hay a quién preguntar ni contraseña que probar.
    const hubless = !state.hub_emparejado && !state.hub.instalado;
    let red = hubless ? null : await invoke("equipos_hub");
    // Con la contraseña recordada se entra solo. Un intento hasta que vuelva a haber sesión, para
    // no insistir contra un hub que la rechaza.
    if (red === null && !tried) {
      tried = true;
      if (await invoke("entrar_guardada")) red = await invoke("equipos_hub");
    }
    const found = red && red.equipos;
    if (found !== null) tried = false;
    if (mine !== visit) return;
    devices = found;
    hubInfo = red && red.hub;
    paintRequest();
    $("sin-hub").hidden = !hubless;
    $("sesion").hidden = found !== null || hubless;
    $("navegacion").hidden = found === null;
    let listing = null;
    if (found !== null) {
      if (at.equipo && !found.some((d) => d.nombre === at.equipo)) at = { equipo: null, carpeta: null, ruta: "" };
      // Los archivos solo se piden si se están mirando; el estado de los equipos, siempre.
      if (vista === "archivos") {
        const texto = $("q").value.trim();
        if (texto.length >= 2 && $("en-contenido").checked) listing = await searchContents(texto);
        else if (texto.length >= 2) listing = await invoke("buscar_archivos", { equipos: found.map((d) => d.nombre), texto });
        else if (at.carpeta) listing = await invoke("listar", at);
      }
      if (mine !== visit) return;
    }
    const target = found && found.filter((d) => d.nombre === at.equipo)[0];
    $("enviar").hidden = $("enviar-carpeta").hidden = !target;
    $("q").setAttribute("placeholder", t("searchFiles"));
    $("q").setAttribute("aria-label", t("searchFiles"));
    const signature = JSON.stringify([lang, vista, at, sort, picked, found && found.map((d) => [d.nombre, d.conectado, d.carpetas, d.recibe, d.visto, d.en_hub, d.detalle && d.detalle.estado]), listing]);
    if (signature !== painted) {
      painted = signature;
      const here = $("q").value.trim().length >= 2 ? "" : JSON.stringify([at.equipo, at.carpeta, at.ruta]);
      if (here !== markedAt) marked.clear();
      markedAt = here;
      paintTree();
      if (found !== null && vista === "archivos") {
        crumbs();
        paintRows(listing);
      }
      if (vista === "mapa") paintMap();
      paintSelection();
    }
    // Las cifras del monitor cambian solas: se repinta la ficha, sin quitar el foco de un botón.
    const figures = JSON.stringify([hubInfo, devices]);
    if (vista === "mapa" && devices !== null && figures !== paintedNode && !$("nodo").contains(document.activeElement)) {
      paintedNode = figures;
      paintNodeInfo();
    }
  } catch (e) {
    if (mine === visit) say(String(e), true);
  }
}

for (const button of document.querySelectorAll("#barra button")) {
  button.addEventListener("click", () => {
    if (!state) return;
    go(button.dataset.vista);
  });
}
$("ir-equipo").addEventListener("click", () => go("equipo"));
$("actualizar").addEventListener("click", async () => {
  const button = $("actualizar");
  button.classList.add("girando");
  painted = "";
  last = "";
  contents = null;
  await Promise.all([refresh(), explore()]);
  setTimeout(() => button.classList.remove("girando"), 400);
});
// Al volver a la ventana se pone todo al día sin esperar al reloj (en macOS los temporizadores de una
// ventana tapada se frenan).
window.addEventListener("focus", () => { last = ""; painted = ""; refresh(); });
document.addEventListener("visibilitychange", () => { if (!document.hidden) { painted = ""; refresh(); } });
$("ir-ajustes").addEventListener("click", () => go("ajustes"));
$("mapa-entrar").addEventListener("click", () => go("archivos"));
$("navegador").addEventListener("click", (e) => act(e.target, "", () => invoke("abrir_archivos")));
$("mostrar").addEventListener("click", (e) => act(e.target, "", () => invoke("mostrar_descarga")));
$("bandeja-boton").addEventListener("click", (e) =>
  act(e.target, "", () => invoke("bandeja", { encender: !state.bandeja })));
$("indice-boton").addEventListener("click", (e) =>
  act(e.target, "", () => invoke("indexar", { encender: !state.indice })));
$("bandeja-abrir").addEventListener("click", (e) => act(e.target, "", () => invoke("abrir_bandeja")));
// Manda archivos a un equipo con la orden `command` ("enviar" pregunta cuáles; "enviar_soltado" usa lo soltado).
function sendTo(equipo, command, carpetas) {
  transfer(t("sendingTitle", { device: clean(equipo) }), command, { equipo, carpetas: Boolean(carpetas) }, sentText, false);
}
$("enviar").addEventListener("click", () => sendTo(at.equipo, "enviar"));
$("enviar-carpeta").addEventListener("click", () => sendTo(at.equipo, "enviar", true));

// Arrastrar desde el sistema: el sistema avisa por dónde va (Rust, en píxeles de la página) y las rutas
// se quedan en Rust; la ventana solo decide a qué equipo van.
function dropTarget(x, y) {
  const el = document.elementFromPoint(x, y);
  if (!el) return null;
  const device = el.closest("[data-equipo]");
  const name = device ? device.dataset.equipo : vista === "archivos" && at.equipo && el.closest("#explorador") ? at.equipo : null;
  if (name) {
    const target = devices && devices.filter((d) => d.nombre === name)[0];
    return { kind: "equipo", name, node: device || document.querySelector(".tabla"), ok: Boolean(target) };
  }
  if (vista === "equipo" && el.closest("#zona-carpetas")) return { kind: "carpetas", node: $("zona-carpetas"), ok: true };
  return null;
}

function markDrop(target) {
  for (const node of document.querySelectorAll(".suelta-si, .suelta-no")) node.classList.remove("suelta-si", "suelta-no");
  if (target) target.node.classList.add(target.ok ? "suelta-si" : "suelta-no");
}

window.__TAURI__.event.listen("arrastre-main", (event) => {
  const p = event.payload;
  if (p.fase === "sale") return markDrop(null);
  const target = dropTarget(p.x, p.y);
  if (p.fase !== "suelta") return markDrop(target);
  markDrop(null);
  if (!target) say(t("dropNowhere"), true);
  else if (target.kind === "carpetas") act($("anadir"), "", () => invoke("anadir_soltado"));
  else if (!target.ok) say(t("dropNowhere"), true);
  else sendTo(target.name, "enviar_soltado");
});

// Lo pedido desde el menú de un archivo: se enseña y no se hace nada hasta confirmarlo.
let requestPainted = "";
let shown = { enviar: 0, compartir: 0 };

async function paintRequest() {
  const p = await invoke("pedido").catch(() => null);
  if (!p) return;
  const names = (devices || []).map((d) => [d.nombre, d.conectado]);
  const signature = JSON.stringify([lang, p, names]);
  if (signature === requestPainted) return;
  requestPainted = signature;
  shown = { enviar: p.enviar.length, compartir: p.compartir.length };
  for (const kind of ["enviar", "compartir"]) {
    $("pedido-" + kind).hidden = !p[kind].length;
    const ul = $("pedido-" + kind + "-lista");
    ul.textContent = "";
    for (const path of p[kind]) ul.appendChild(element("li", "", clean(path)));
  }
  $("pedido").hidden = !p.enviar.length && !p.compartir.length;
  const select = $("pedido-equipo");
  const chosen = select.value;
  select.textContent = "";
  for (const [name, online] of names) {
    const option = element("option", "", online ? clean(name) : t("deviceWaits", { name: clean(name) }));
    option.value = name;
    select.appendChild(option);
  }
  if (names.some(([name]) => name === chosen)) select.value = chosen;
  $("pedido-si").disabled = !names.length;
  $("pedido-sesion").hidden = Boolean(names.length);
}

window.__TAURI__.event.listen("pedido", () => { explore(); paintRequest(); });
$("pedido-si").addEventListener("click", async () => {
  const equipo = $("pedido-equipo").value;
  const n = shown.enviar;
  $("pedido-enviar").hidden = true;
  await transfer(t("sendingTitle", { device: clean(equipo) }), "pedido_enviar", { equipo, n }, sentText, false);
  requestPainted = "";
  paintRequest();
});
$("pedido-compartir-si").addEventListener("click", (e) =>
  act(e.target, "", () => invoke("pedido_compartir", { n: shown.compartir })));
for (const [button, compartir, kind] of [["pedido-no", false, "enviar"], ["pedido-compartir-no", true, "compartir"]]) {
  $(button).addEventListener("click", async () => {
    await invoke("pedido_descartar", { compartir, n: shown[kind] });
    paintRequest();
  });
}

// Menús contextuales y widget del escritorio.
async function loadIntegrations() {
  const found = await invoke("integraciones").catch((e) => say(String(e), true));
  if (!found) return;
  list("integraciones", found.lista, "", (i) => {
    const button = element("button", "", t(i.instalada ? "uninstall" : "install"));
    button.setAttribute("aria-label", button.textContent + " " + i.nombre);
    button.addEventListener("click", () => act(button, "", async () => {
      await invoke("integrar", { id: i.id, poner: !i.instalada });
      await loadIntegrations();
    }));
    return [i.nombre, "", button];
  });
  $("integraciones-nota").textContent = found.nota || "";
}
$("abrir-panel").addEventListener("click", () => invoke("abrir_panel"));

// Maletines: primero se enseña qué va a pasar y solo eso se aplica.
async function lookAt(id) {
  $("maletin-plan").hidden = true;
  const v = await invoke("maletin_ver", { id });
  list("maletin-lineas", v.lineas, t("bcSame"), (line) => [line]);
  $("maletin-muchos").checked = false;
  $("maletin-muchos-caja").hidden = !v.muchos;
  $("maletin-plan").hidden = false;
}
$("maletin-si").addEventListener("click", (e) => act(e.target, t("bcApplying"), async () => {
  const done = await invoke("maletin_aplicar", { muchos: $("maletin-muchos").checked });
  $("maletin-plan").hidden = true;
  return done;
}));
$("maletin-no").addEventListener("click", () => { $("maletin-plan").hidden = true; });
$("maletin-nuevo").addEventListener("submit", (e) => {
  e.preventDefault();
  const form = e.target;
  act(form.querySelector("button"), "", async () => {
    const code = await invoke("maletin_nuevo", { equipo: form.elements.equipo.value, codigo: form.elements.codigo.value });
    $("maletin-codigo").textContent = code || "";
    $("maletin-codigo").hidden = !code;
    return code ? t("bcCreated") : "";
  });
});

// De una vez: marcar casilla a casilla repintaba la de arriba a mitad y la desmarcaba.
$("todos").addEventListener("change", (e) => {
  const on = e.target.checked;
  marked.clear();
  if (on) for (const tr of rowList()) marked.add(tr.dataset.key);
  syncMarks();
});
$("desmarcar").addEventListener("click", () => {
  marked.clear();
  painted = "";
  explore();
});
// Lo marcado, tal como lo piden las órdenes de Rust.
function selection() {
  const names = (kind) => Array.from(marked).filter((k) => k[0] === kind).map((k) => k.slice(2));
  return { equipo: at.equipo, carpeta: at.carpeta, base: at.ruta, carpetas: names("d"), archivos: names("f"), todo: $("todos").checked };
}

const downloadedText = (r) => t("downloadedMany", { done: r.hechos, skipped: r.saltados, failed: r.fallidos, path: clean(r.carpeta) });
const sentText = (r) => r.en_espera
  ? t("queuedSummary", { n: r.en_espera })
  : t("sentSummary", { done: r.hechos, skipped: r.saltados, failed: r.fallidos });

$("bajar-varios").addEventListener("click", () =>
  transfer(t("downloadingTitle", { name: clean(at.carpeta) }), "descargar_varios", selection(), downloadedText, true));
$("enviar-marcados").addEventListener("click", () => {
  const destino = $("destino").value;
  transfer(t("sendingTitle", { device: clean(destino) }), "reenviar", Object.assign({ destino }, selection()), sentText, false);
});
let typing;
$("q").addEventListener("input", () => {
  clearTimeout(typing);
  typing = setTimeout(explore, 200);
});
// Tablón del hub: textos y enlaces entre equipos. Siempre como texto.
async function paintBoard() {
  const notes = await invoke("notas");
  $("t-lista").replaceChildren(...notes.map((note) => {
    const row = element("li");
    row.append(element("span", "nota-texto", note.text));
    const copy = element("button", "plano", t("boardCopy"));
    copy.addEventListener("click", () => navigator.clipboard.writeText(note.text).then(() => say(t("boardCopied")), (e) => say(String(e), true)));
    const gone = element("button", "plano", t("boardDelete"));
    gone.addEventListener("click", () => act(gone, "", async () => { await invoke("nota_borrar", { id: note.id }); await paintBoard(); }));
    row.append(copy, gone);
    return row;
  }));
}
$("tablon-boton").addEventListener("click", () => {
  const open = $("tablon").hidden;
  $("tablon").hidden = !open;
  $("tablon-boton").setAttribute("aria-expanded", String(open));
  if (open) paintBoard().catch((e) => say(String(e), true));
});
$("t-enviar").addEventListener("click", () => {
  const texto = $("t-nota").value;
  if (!texto.trim()) return;
  act($("t-enviar"), "", async () => {
    await invoke("nota_enviar", { texto });
    $("t-nota").value = "";
    await paintBoard();
  });
});
$("salir").addEventListener("click", async () => {
  await invoke("salir");
  at = { equipo: null, carpeta: null, ruta: "" };
  explore();
});
$("entrar").addEventListener("submit", (e) => {
  e.preventDefault();
  const form = e.target;
  act(form.querySelector("button"), t("signingIn"), async () => {
    const warning = await invoke("entrar", { clave: $("f-entrar").value, recordar: $("recordar").checked });
    form.reset();
    await explore();
    if (warning) say(warning, true);
  });
});
setInterval(explore, 5000);

for (const input of document.querySelectorAll("#ajustes input")) {
  input.addEventListener("change", async () => {
    const value = (name) => document.querySelector("input[name=" + name + "]:checked").value;
    const ajustes = { idioma: value("idioma"), tema: value("tema"), trozos: $("trozos").checked };
    await act(input, "", () => invoke("ajustes", ajustes));
    input.focus();
  });
}

// ---- Esquema de la red: el hub en el centro y los equipos alrededor ----

const SVGNS = "http://www.w3.org/2000/svg";

function svg(tag, attrs, text) {
  const node = document.createElementNS(SVGNS, tag);
  for (const name in attrs || {}) node.setAttribute(name, attrs[name]);
  if (text) node.textContent = text;
  return node;
}

const GLYPHS = {
  equipo: "M4 5h16v11H4zM2 19h20",
  hub: "M12 9v6M5 19v-4h14v4M12 3a3 3 0 1 0 0 6 3 3 0 0 0 0-6z",
};

function mapNode(key, label, x, y, r, kind, online, glyph) {
  const g = svg("g", {
    "class": "nodo" + (kind === "hub" ? " hub" : "") + (online ? " activo" : "") + (picked === key ? " elegido" : ""),
    transform: "translate(" + x + " " + y + ")",
    tabindex: "0",
    role: "button",
    "aria-label": label + (kind === "hub" ? "" : ", " + t(online ? "online" : "offline")),
  });
  g.appendChild(svg("circle", { "class": "cuerpo", r: r }));
  const scale = (r * 0.62) / 12;
  g.appendChild(svg("path", { "class": "glifo", d: glyph, transform: "scale(" + scale + ") translate(-12 -12)" }));
  if (kind !== "hub") g.appendChild(svg("circle", { "class": "estado-punto", cx: r * 0.72, cy: -r * 0.72, r: 5 }));
  g.appendChild(svg("text", { y: r + 16 }, label.length > 20 ? label.slice(0, 19) + "…" : label));
  const pick = () => { picked = key; painted = ""; paintMap(); };
  g.addEventListener("click", pick);
  g.addEventListener("keydown", (e) => { if (e.key === "Enter" || e.key === " ") { e.preventDefault(); pick(); } });
  return g;
}

function paintMap() {
  const map = $("mapa");
  const signed = devices !== null;
  $("sin-red").hidden = signed || !state;
  $("mapa-caja").hidden = !signed;
  map.textContent = "";
  if (!signed) {
    $("mapa-nota").textContent = "";
    return;
  }
  if (picked && picked !== "#hub" && !devices.some((d) => d.nombre === picked)) picked = null;
  const [cx, cy, rx, ry] = [320, 200, 230, 135];
  const links = svg("g");
  const nodes = svg("g");
  // El equipo que además es el hub no va aparte: es el nodo central.
  const central = devices.find((d) => d.en_hub);
  if (central && picked === "#hub") picked = central.nombre;
  const others = devices.filter((d) => d !== central);
  others.forEach((d, i) => {
    const angle = -Math.PI / 2 + (2 * Math.PI * i) / others.length;
    const [x, y] = [cx + rx * Math.cos(angle), cy + ry * Math.sin(angle)];
    links.appendChild(svg("line", { "class": "enlace" + (d.conectado ? " activo" : ""), x1: cx, y1: cy, x2: x, y2: y }));
    const node = mapNode(d.nombre, clean(d.nombre), x, y, others.length > 10 ? 18 : 24, "equipo", d.conectado, GLYPHS.equipo);
    node.dataset.equipo = d.nombre; // también se puede soltar archivos encima
    nodes.appendChild(node);
  });
  map.appendChild(links);
  map.appendChild(nodes);
  const hubNode = mapNode(central ? central.nombre : "#hub", central ? clean(central.nombre) : t("hubNav"), cx, cy, 32, "hub", true, GLYPHS.hub);
  if (central) hubNode.dataset.equipo = central.nombre;
  map.appendChild(hubNode);
  const online = devices.filter((d) => d.conectado).length;
  $("mapa-nota").textContent = devices.length ? t("networkCount", { online: online, total: devices.length }) : t("networkEmpty");
  paintNodeInfo();
}

function span(seconds) {
  const minutes = Math.floor(seconds / 60);
  return Math.floor(minutes / 60) + " h " + (minutes % 60) + " min";
}

function infoRow(dl, name, value) {
  dl.appendChild(element("dt", "", name));
  const dd = element("dd");
  if (typeof value === "string") dd.textContent = value;
  else dd.appendChild(value);
  dl.appendChild(dd);
}

function paintNodeInfo() {
  const box = $("nodo");
  box.textContent = "";
  if (!picked) {
    box.appendChild(element("p", "ayuda", t("networkPick")));
    return;
  }
  const dl = element("dl");
  const actions = element("div", "acciones-fila");
  const d = devices.filter((x) => x.nombre === picked)[0];
  const isHub = picked === "#hub" || (d && d === devices.find((x) => x.en_hub));
  box.appendChild(element("h3", "", d ? clean(d.nombre) : t("hubNav")));
  if (isHub) {
    if (d) box.appendChild(element("p", "ayuda", t("hubNav")));
    const online = devices.filter((d) => d.conectado).length;
    infoRow(dl, t("nodeAddress"), state.hub_emparejado ? clean(state.hub_emparejado) : t("onThisDevice"));
    infoRow(dl, t("nodeDevices"), t("networkCount", { online: online, total: devices.length }));
    if (hubInfo) {
      infoRow(dl, t("nodeVersion"), clean(hubInfo.version));
      infoRow(dl, t("nodeUptime"), span(hubInfo.uptime));
      if (hubInfo.free !== null) infoRow(dl, t("nodeHubFree"), bytes(hubInfo.free));
      infoRow(dl, t("nodeTransfers"), String(hubInfo.transfers));
    }
    const web = element("button", d ? "" : "primario", t("openWebPage"));
    web.addEventListener("click", () => act(web, "", () => invoke("abrir_archivos")));
    actions.appendChild(web);
  }
  if (d) {
    const state = d.detalle ? d.detalle.estado : d.conectado ? "online" : "off";
    const status = element("p", "estado" + (d.conectado ? " activo" : ""), t({ online: "online", silent: "silent", old: "oldAgent", off: "offline" }[state]));
    box.appendChild(status);
    if (!d.conectado) infoRow(dl, t("nodeLastSeen"), d.visto ? new Date(d.visto * 1000).toLocaleString(lang) : t("never"));
    const shares = Object.keys(d.carpetas || {});
    const list = element("ul");
    for (const share of shares.slice(0, 8)) list.appendChild(element("li", "", clean(share) + " · " + filesCount(d.carpetas[share])));
    if (shares.length > 8) list.appendChild(element("li", "", "…"));
    infoRow(dl, t("nodeFolders"), shares.length ? list : t("noShares"));
    infoRow(dl, t("nodeReceives"), t(d.recibe ? "yes" : "no"));
    const x = d.detalle || {};
    if (x.version) infoRow(dl, t("nodeVersion"), clean(x.version));
    if (x.sistema) infoRow(dl, t("nodeSystem"), clean(x.sistema));
    if (x.latencia != null) infoRow(dl, t("nodeLatency"), x.latencia + " ms");
    if (x.libre != null) infoRow(dl, t("nodeFree"), bytes(x.libre));
    if (x.encendido != null) infoRow(dl, t("nodeUptime"), span(x.encendido));
    if (x.cola) infoRow(dl, t("nodeQueued"), String(x.cola));
    if (x.historial && x.historial.length) {
      const changes = element("ul");
      for (const [when, up] of x.historial.slice(-6).reverse()) {
        changes.appendChild(element("li", "", new Date(when * 1000).toLocaleTimeString(lang) + " · " + t(up ? "online" : "offline")));
      }
      infoRow(dl, t("nodeHistory"), changes);
    }
    const files = element("button", "primario", t("viewFiles"));
    files.addEventListener("click", () => move(d.nombre));
    actions.appendChild(files);
    const send = element("button", "", t("sendFiles"));
    send.addEventListener("click", () => sendTo(d.nombre, "enviar"));
    actions.appendChild(send);
    const sendFolder = element("button", "", t("sendFolder"));
    sendFolder.addEventListener("click", () => sendTo(d.nombre, "enviar", true));
    actions.appendChild(sendFolder);
  }
  box.appendChild(dl);
  box.appendChild(actions);
}

// ---- Visor de archivos ----

// El visor muestra lo que el navegador sabe enseñar sin ejecutar nada. Rust vuelve a comprobarlo: esto solo decide qué botón sale.
const VIEW_KINDS = [
  ["imagen", /^(jpe?g|png|gif|webp|bmp|svg|avif)$/],
  ["audio", /^(mp3|m4a|aac|wav|ogg|oga|opus|flac)$/],
  ["video", /^(mp4|m4v|mov|webm|ogv|mkv)$/],
  ["pdf", /^pdf$/],
  ["texto", /^(txt|md|markdown|log|csv|tsv|json|ya?ml|ini|toml|xml)$/],
];
const IMAGE_MAX = 48 * 1024 * 1024;

function viewKind(name) {
  const dot = name.lastIndexOf(".");
  const ext = dot < 0 ? "" : name.slice(dot + 1).toLowerCase();
  for (const [kind, pattern] of VIEW_KINDS) if (pattern.test(ext)) return kind;
  return null;
}

// Rust sirve esto por un esquema propio: la contraseña del hub nunca llega a la ventana.
function viewUrl(args) {
  const base = state.windows ? "http://rede.localhost/v/" : "rede://localhost/v/";
  return base + [args.equipo, args.carpeta].concat(args.ruta.split("/")).map(encodeURIComponent).join("/");
}

let viewer = null; // { items, i }
let viewToken = 0;
let pdf = null;

function viewMessage(text) {
  const body = $("visor-cuerpo");
  body.textContent = "";
  body.appendChild(element("p", "mensaje", text));
}

function stopViewing() {
  viewToken++;
  if (pdf) {
    if (pdf.task) pdf.task.cancel();
    pdf.doc.destroy();
    pdf = null;
  }
  const body = $("visor-cuerpo");
  for (const media of body.querySelectorAll("audio, video")) {
    media.pause();
    media.removeAttribute("src");
    media.load();
  }
  body.textContent = "";
}

function openViewer(items, i) {
  if (!items.length || i < 0) return;
  viewer = { items: items, i: i };
  $("visor").hidden = false;
  showViewed();
  $("visor-cerrar").focus();
}

function closeViewer() {
  stopViewing();
  $("visor").hidden = true;
  viewer = null;
}

function showViewed() {
  stopViewing();
  const mine = viewToken;
  const item = viewer.items[viewer.i];
  const kind = viewKind(item.name);
  const url = viewUrl(item.args);
  $("visor-nombre").textContent = clean(item.name);
  $("visor-pos").textContent = viewer.items.length > 1 ? (viewer.i + 1) + " / " + viewer.items.length : "";
  $("visor-ant").hidden = $("visor-sig").hidden = viewer.items.length < 2;
  $("visor-ant").disabled = viewer.i === 0;
  $("visor-sig").disabled = viewer.i === viewer.items.length - 1;
  const body = $("visor-cuerpo");
  if (kind === "imagen") {
    if (item.size > IMAGE_MAX) return viewMessage(t("viewTooBig"));
    const img = element("img");
    img.alt = clean(item.name);
    img.addEventListener("error", () => viewToken === mine && viewMessage(t("viewError")));
    img.src = url;
    body.appendChild(img);
  } else if (kind === "audio" || kind === "video") {
    const media = element(kind);
    media.controls = true;
    media.preload = "metadata";
    if (kind === "video") media.setAttribute("playsinline", "");
    media.addEventListener("error", () => viewToken === mine && viewMessage(t("viewError")));
    media.src = url;
    body.appendChild(media);
  } else if (kind === "texto") {
    viewMessage(t("loading"));
    invoke("ver_texto", item.args).then(
      (r) => {
        if (viewToken !== mine) return;
        body.textContent = "";
        body.appendChild(element("pre", "", r.texto));
        if (r.truncado) say(t("viewTruncated", { n: bytes(r.texto.length) }));
      },
      (e) => viewToken === mine && viewMessage(String(e)),
    );
  } else if (kind === "pdf") {
    showPdf(url, mine);
  }
}

let pdfScript = null;

function loadPdfjs() {
  if (!pdfScript) {
    pdfScript = new Promise((ok, fail) => {
      const script = document.createElement("script");
      script.src = "vendor/pdfjs/pdf.min.js";
      script.onload = () => {
        window.pdfjsLib.GlobalWorkerOptions.workerSrc = "vendor/pdfjs/pdf.worker.min.js";
        ok(window.pdfjsLib);
      };
      script.onerror = () => { pdfScript = null; fail(new Error("pdf.js")); };
      document.head.appendChild(script);
    });
  }
  return pdfScript;
}

// pdf.js solo pide trozos por http(s); con rede:// lo hacemos nosotros: nunca se baja el PDF entero.
async function pdfRange(lib, url) {
  const get = async (from, to) => {
    const r = await fetch(url, { headers: { Range: "bytes=" + from + "-" + to } });
    if (r.status !== 206) throw new Error("range");
    return r;
  };
  const first = await get(0, 1048575);
  const total = Number((first.headers.get("content-range") || "").split("/")[1]);
  if (!total) throw new Error("size");
  const transport = new lib.PDFDataRangeTransport(total, new Uint8Array(await first.arrayBuffer()));
  transport.requestDataRange = (begin, end) => {
    const part = async (from) => {
      if (from >= end) return;
      const r = await get(from, Math.min(end, from + 2097152) - 1);
      const data = new Uint8Array(await r.arrayBuffer());
      transport.onDataRange(from, data);
      return part(from + data.length);
    };
    part(begin).catch(() => {});
  };
  return transport;
}

async function showPdf(url, mine) {
  viewMessage(t("loading"));
  try {
    const lib = await loadPdfjs();
    // Sin eval y con la descarga a trozos (Range): el PDF no se baja entero para abrirlo.
    const doc = await lib.getDocument({ range: await pdfRange(lib, url), isEvalSupported: false, disableAutoFetch: true, disableStream: true }).promise;
    if (viewToken !== mine) return doc.destroy();
    const body = $("visor-cuerpo");
    body.textContent = "";
    const root = element("div", "pdf");
    const bar = element("div", "pdf-barra");
    const sheet = element("div", "pdf-hoja");
    const canvas = element("canvas");
    sheet.appendChild(canvas);
    const small = (label, text, action) => {
      const b = element("button", "icono", text);
      b.setAttribute("aria-label", t(label));
      b.title = t(label);
      b.addEventListener("click", action);
      return b;
    };
    const where = element("span", "cuenta");
    pdf = { doc: doc, n: 1, zoom: 1, job: 0, task: null };
    const go = (n) => { pdf.n = Math.max(1, Math.min(doc.numPages, n)); draw(); };
    pdf.go = go;
    bar.appendChild(small("previous", "‹", () => go(pdf.n - 1)));
    bar.appendChild(where);
    bar.appendChild(small("next", "›", () => go(pdf.n + 1)));
    bar.appendChild(small("zoomOut", "−", () => { pdf.zoom = Math.max(0.4, pdf.zoom / 1.25); draw(); }));
    bar.appendChild(small("zoomIn", "+", () => { pdf.zoom = Math.min(4, pdf.zoom * 1.25); draw(); }));
    root.appendChild(bar);
    root.appendChild(sheet);
    body.appendChild(root);
    const draw = async () => {
      const state = pdf;
      const job = ++state.job;
      if (state.task) state.task.cancel();
      where.textContent = t("pdfPage", { n: state.n, total: doc.numPages });
      const page = await doc.getPage(state.n);
      if (pdf !== state || job !== state.job) return;
      const base = page.getViewport({ scale: 1 });
      let scale = ((sheet.clientWidth - 24) / base.width) * state.zoom;
      const ratio = Math.min(window.devicePixelRatio || 1, 2);
      // Un lienzo enorme gasta memoria de más: se limita a unos 16 millones de píxeles.
      scale = Math.min(scale, Math.sqrt(16e6 / (base.width * base.height)) / ratio);
      const view = page.getViewport({ scale: scale * ratio });
      canvas.width = Math.floor(view.width);
      canvas.height = Math.floor(view.height);
      canvas.style.width = Math.floor(view.width / ratio) + "px";
      canvas.style.height = Math.floor(view.height / ratio) + "px";
      state.task = page.render({ canvasContext: canvas.getContext("2d"), viewport: view });
      try {
        await state.task.promise;
      } catch (e) {
        if (!e || e.name !== "RenderingCancelledException") throw e;
      }
    };
    draw();
  } catch (e) {
    if (viewToken === mine) viewMessage(t("viewError"));
  }
}

$("visor-cerrar").addEventListener("click", closeViewer);
$("visor-ant").addEventListener("click", () => { viewer.i--; showViewed(); });
$("visor-sig").addEventListener("click", () => { viewer.i++; showViewed(); });
$("visor-bajar").addEventListener("click", () => {
  const item = viewer.items[viewer.i];
  download($("visor-bajar"), item.name, item.size, item.args);
});
document.addEventListener("keydown", (e) => {
  if ($("visor").hidden) return;
  if (e.key === "Escape") closeViewer();
  else if (e.key === "ArrowLeft" && viewer.i > 0 && !pdf) { viewer.i--; showViewed(); }
  else if (e.key === "ArrowRight" && viewer.i < viewer.items.length - 1 && !pdf) { viewer.i++; showViewed(); }
  else if (pdf && (e.key === "ArrowLeft" || e.key === "ArrowRight" || e.key === "PageUp" || e.key === "PageDown")) {
    e.preventDefault();
    pdf.go(pdf.n + (e.key === "ArrowLeft" || e.key === "PageUp" ? -1 : 1));
  }
});

// ---- Fuera de casa (Tailscale) ----

let tsToken = 0;

function check(list, ok, text, detail) {
  const li = element("li", ok ? "ok" : "mal");
  const box = element("span", "", text);
  if (detail) box.appendChild(element("span", "detalle", detail));
  li.appendChild(box);
  list.appendChild(li);
}

async function loadTailscale() {
  const mine = ++tsToken;
  let ts;
  try {
    ts = await invoke("tailscale");
  } catch (e) {
    return say(String(e), true);
  }
  if (mine !== tsToken) return;
  const list = $("ts-lista");
  list.textContent = "";
  check(list, ts.instalado, t(ts.instalado ? "tsInstalled" : "tsNotInstalled"), ts.instalado ? "" : t("tsNotInstalledHint"));
  if (ts.instalado) {
    check(list, ts.conectado, t(ts.conectado ? "tsConnected" : "tsDown"),
      ts.conectado ? (ts.ip || "") : t("tsDownHint", { state: ts.estado || "?" }));
  }
  if (ts.hub_instalado) {
    check(list, true, t("tsHubOn"));
    check(list, ts.hub_en_red, t("tsHubNet"), ts.hub_en_red ? "" : t("tsHubNetHint"));
    check(list, ts.hub_clave, t("tsPass"), ts.hub_clave ? "" : t("tsPassHint"));
    if (ts.nombre) check(list, ts.hub_nombre, t("tsCert"));
  }
  const ready = ts.conectado && ts.hub_instalado && ts.hub_en_red && ts.hub_clave && ts.hub_nombre;
  const summary = $("ts-resumen");
  if (!ts.instalado || !ts.conectado) {
    summary.textContent = t(ts.instalado ? "tsDown" : "tsNotInstalled");
    summary.className = "estado fallo";
  } else if (!ts.hub_instalado) {
    summary.textContent = t("tsOnlyAgent");
    summary.className = "estado activo";
  } else {
    summary.textContent = t(ready ? "tsReady" : "tsAlmost");
    summary.className = "estado " + (ready ? "activo" : "fallo");
  }
  const can = ts.conectado && ts.hub_instalado && ts.hub_clave;
  $("ts-configurar").hidden = ready || !ts.instalado;
  $("ts-configurar").disabled = !can;
  $("ts-ayuda").textContent = can || ready ? "" : t(!ts.conectado ? "tsDownHint" : !ts.hub_instalado ? "tsNeedHub" : "tsPassHint", { state: ts.estado || "?" });
  const data = $("ts-datos");
  data.textContent = "";
  const host = ts.nombre || ts.ip || "";
  if (ts.ip) infoRow(data, t("tsIp"), ts.ip);
  if (ts.nombre) infoRow(data, t("tsName"), ts.nombre);
  infoRow(data, t("tsPort"), String(ts.puerto));
  if (host) infoRow(data, t("tsAddr"), "https://" + host + ":" + ts.puerto);
  $("ts-orden").textContent = "rede install-service hub --bind 0.0.0.0" + (ts.nombre ? " --name " + ts.nombre : "");
}

$("ts-revisar").addEventListener("click", loadTailscale);
$("ts-configurar").addEventListener("click", (e) =>
  act(e.target, t("tsWorking"), async () => {
    const note = await invoke("tailscale_configurar");
    await loadTailscale();
    return note;
  }));
setInterval(() => { if (vista === "ajustes" && !document.hidden) loadTailscale(); }, 10000);

// Barra de la ventana propia. En macOS los círculos van a la izquierda.
if (/Mac/.test(navigator.platform + navigator.userAgent)) document.documentElement.classList.add("mac");
const appWindow = window.__TAURI__.window.getCurrentWindow();
$("v-min").addEventListener("click", () => appWindow.minimize());
$("v-max").addEventListener("click", () => appWindow.toggleMaximize());
$("v-cerrar").addEventListener("click", () => appWindow.close());

darkSystem.addListener(paintTheme);
say("");
refresh();
setInterval(refresh, 2000);
