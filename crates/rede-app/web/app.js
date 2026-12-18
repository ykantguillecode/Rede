"use strict";
// Todo texto que venga de fuera (nombres de la red, errores) se pone con textContent.
const invoke = window.__TAURI__.core.invoke;
const $ = (id) => document.getElementById(id);
let last = "";
let state = null;
let openedPairing = false;
let vista = null;
let choice = null;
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

const VIEWS = { archivos: "explorador", equipo: "principal", hub: "hub", ajustes: "ajustes" };

function showView(s) {
  const first = s.primera_vez && !s.windows;
  // Al entrar se abre el explorador si hay hub que explorar; si no, lo que falta por hacer.
  if (!first && vista === null) vista = s.hub_emparejado || s.hub.instalado ? "archivos" : "equipo";
  document.body.className = first ? "primera" : "";
  $("inicio").hidden = !first;
  for (const name of ["barra", "lateral", "pie"]) $(name).hidden = first;
  for (const name in VIEWS) $(VIEWS[name]).hidden = first || vista !== name;
  for (const button of document.querySelectorAll("#barra button"))
    button.setAttribute("aria-pressed", String(button.dataset.vista === vista));
  $("nav-hub").hidden = s.windows;
}

function go(name) {
  vista = name;
  showView(state);
  if (name === "archivos") explore();
}

function render(s) {
  lang = s.idioma;
  theme = s.tema;
  paintTheme();
  translate();
  showView(s);
  for (const input of document.querySelectorAll("#ajustes input"))
    input.checked = input.value === (input.name === "idioma" ? lang : theme);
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

  status("agente-estado", s.agente);
  $("bandeja-boton").textContent = t(s.bandeja ? "turnOff" : "turnOn");
  $("bandeja-boton").setAttribute("aria-label", t(s.bandeja ? "turnOff" : "turnOn") + " " + t("receive"));
  $("bandeja-estado").textContent = s.bandeja ? t("receivingIn", { path: s.bandeja }) : t("receiveHint");
  $("bandeja-abrir").hidden = !s.bandeja;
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
  try {
    const s = await invoke("estado");
    const text = JSON.stringify(s);
    // Redibujar solo si algo cambia: si no, un clic podría caer en un botón recién sustituido.
    if (text !== last) {
      last = text;
      const first = state === null;
      state = s;
      render(s);
      if (first || vista === "archivos") explore();
    }
  } catch (e) {
    paintTheme(); // para que se vea el error
    $("resumen").textContent = t("cannotRead");
    say(String(e), true);
  }
}

$("aviso-cerrar").addEventListener("click", () => say(""));

for (const option of document.querySelectorAll(".opcion")) {
  option.addEventListener("click", () => {
    const hub = option.dataset.hub === "1";
    const agente = option.dataset.agente === "1";
    // El hub pide primero su contraseña, aquí mismo.
    $("nueva-clave").hidden = !hub;
    choice = { hub: hub, agente: agente };
    for (const other of document.querySelectorAll(".opcion"))
      other.setAttribute("aria-pressed", String(hub && other === option));
    if (hub) $("f-primera").focus();
    else act(option, t("preparing"), () => invoke("elegir", choice));
  });
}

$("nueva-clave").addEventListener("submit", (e) => {
  e.preventDefault();
  const form = e.target;
  act(form.querySelector("button"), t("preparing"), async () => {
    await invoke("elegir", { hub: choice.hub, agente: choice.agente, clave: $("f-primera").value });
    form.reset();
  });
});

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
  return n.toLocaleString(lang, { maximumFractionDigits: i && n < 10 ? 1 : 0 }) + " " + units[i];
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

async function download(button, name, size, args) {
  button.disabled = true;
  $("mostrar").hidden = true;
  const progress = new window.__TAURI__.core.Channel();
  const tell = (done) => say(t("downloading", { name: clean(name), done: bytes(done), total: bytes(size) }));
  progress.onmessage = tell;
  tell(0);
  try {
    const path = await invoke("descargar", Object.assign({ progreso: progress }, args));
    say(path ? t("downloaded", { path: clean(path) }) : "");
    $("mostrar").hidden = !path;
  } catch (e) {
    say(String(e), true);
  }
  button.disabled = false;
}

function tableRow(cells) {
  const tr = element("tr");
  const [name, size, date, action] = cells;
  for (const [className, content] of [["", name], ["num", size], ["fecha", date], ["", action]]) {
    const td = element("td", className);
    if (typeof content === "string") td.textContent = content;
    else if (content) td.appendChild(content);
    tr.appendChild(td);
  }
  return tr;
}

function folderButton(name, equipo, carpeta, ruta) {
  const button = element("button", "carpeta", "▸ " + clean(name));
  button.addEventListener("click", () => move(equipo, carpeta, ruta));
  return button;
}

function fileRow(label, name, size, mtime, args, online) {
  const button = element("button", "bajar", t("download"));
  button.setAttribute("aria-label", t("download") + " " + clean(name));
  button.disabled = !online;
  button.addEventListener("click", () => download(button, name, size, args));
  return tableRow([label, bytes(size), new Date(mtime * 1000).toLocaleDateString(lang), button]);
}

// Lo marcado en la carpeta que se está viendo: "d:nombre" o "f:nombre".
const marked = new Set();
let markedAt = "";
let batch = false;

function paintSelection() {
  $("seleccion").hidden = !marked.size;
  $("bajar-varios").textContent = t("downloadSelected", { n: marked.size });
  $("bajar-varios").disabled = batch || !devices || !devices.some((d) => d.nombre === at.equipo && d.conectado);
}

function mark(key, name, content) {
  const box = element("input");
  box.type = "checkbox";
  box.checked = marked.has(key);
  box.setAttribute("aria-label", t("select") + " " + clean(name));
  box.addEventListener("change", () => {
    if (box.checked) marked.add(key);
    else marked.delete(key);
    paintSelection();
  });
  const label = element("div", "marcable");
  label.appendChild(box);
  label.appendChild(content);
  return label;
}

function paintRows(listing) {
  const rows = $("filas");
  rows.textContent = "";
  let note = "";
  if (listing && listing.lista) {
    for (const [equipo, carpeta, ruta, size, mtime] of listing.lista) {
      const slash = ruta.lastIndexOf("/");
      const name = ruta.slice(slash + 1);
      const where = element("button", "carpeta", [equipo, carpeta, ruta.slice(0, Math.max(slash, 0))].filter(Boolean).map(clean).join(" / "));
      where.addEventListener("click", () => {
        $("q").value = "";
        move(equipo, carpeta, ruta.slice(0, Math.max(slash, 0)));
      });
      const label = element("div");
      label.appendChild(element("span", "nombre", clean(name)));
      label.appendChild(where);
      const online = devices.some((d) => d.nombre === equipo && d.conectado);
      rows.appendChild(fileRow(label, name, size, mtime, { equipo, carpeta, ruta }, online));
    }
    if (listing.total > listing.lista.length) note = t("narrow", { n: listing.total - listing.lista.length });
    else if (!listing.total) note = t("noHits");
  } else if (!at.equipo) {
    for (const d of devices)
      rows.appendChild(tableRow([folderButton(d.nombre, d.nombre), t(d.conectado ? "online" : "offline"),
        d.visto && !d.conectado ? new Date(d.visto * 1000).toLocaleDateString(lang) : "", null]));
    if (!devices.length) note = t("noDevices");
  } else if (!at.carpeta) {
    const device = devices.filter((d) => d.nombre === at.equipo)[0];
    const shares = device ? Object.keys(device.carpetas) : [];
    for (const share of shares)
      rows.appendChild(tableRow([folderButton(share, at.equipo, share), filesCount(device.carpetas[share]), "", null]));
    if (!shares.length) note = t("noShares");
  } else {
    const device = devices.filter((d) => d.nombre === at.equipo)[0];
    const prefix = at.ruta ? at.ruta + "/" : "";
    for (const [name, count] of listing.carpetas)
      rows.appendChild(tableRow([mark("d:" + name, name, folderButton(name, at.equipo, at.carpeta, prefix + name)), filesCount(count), "", null]));
    for (const [name, size, mtime] of listing.archivos) {
      const args = { equipo: at.equipo, carpeta: at.carpeta, ruta: prefix + name };
      const online = Boolean(device && device.conectado);
      rows.appendChild(fileRow(mark("f:" + name, name, element("span", "nombre", clean(name))), name, size, mtime, args, online));
    }
    if (listing.resto) note = t("andMore", { n: listing.resto });
    else if (!rows.firstChild) note = t("emptyFolder");
    if (device && !device.conectado) note = t("deviceOff") + " " + note;
  }
  $("nota").textContent = note;
}

let tried = false;

// Pide lo que se está mirando y redibuja solo si cambió, para no perder el foco ni un clic.
async function explore() {
  if (!state || vista !== "archivos" || document.hidden) return;
  const mine = ++visit;
  try {
    let found = await invoke("equipos_hub");
    // Con la contraseña recordada se entra solo. Un intento hasta que vuelva a haber sesión, para
    // no insistir contra un hub que la rechaza.
    if (found === null && !tried) {
      tried = true;
      if (await invoke("entrar_guardada")) found = await invoke("equipos_hub");
    }
    if (found !== null) tried = false;
    if (mine !== visit) return;
    devices = found;
    const hubless = found === null && !state.hub_emparejado && !state.hub.instalado;
    $("sin-hub").hidden = !hubless;
    $("sesion").hidden = found !== null || hubless;
    $("navegacion").hidden = found === null;
    let listing = null;
    if (found !== null) {
      if (at.equipo && !found.some((d) => d.nombre === at.equipo)) at = { equipo: null, carpeta: null, ruta: "" };
      const texto = $("q").value.trim();
      if (texto.length >= 2) listing = await invoke("buscar_archivos", { equipos: found.map((d) => d.nombre), texto });
      else if (at.carpeta) listing = await invoke("listar", at);
      if (mine !== visit) return;
    }
    const target = found && found.filter((d) => d.nombre === at.equipo)[0];
    $("enviar").hidden = !(target && target.recibe);
    $("q").setAttribute("placeholder", t("searchFiles"));
    $("q").setAttribute("aria-label", t("searchFiles"));
    const signature = JSON.stringify([lang, at, found && found.map((d) => [d.nombre, d.conectado, d.carpetas]), listing]);
    if (signature !== painted) {
      painted = signature;
      const here = $("q").value.trim().length >= 2 ? "" : JSON.stringify([at.equipo, at.carpeta, at.ruta]);
      if (here !== markedAt) marked.clear();
      markedAt = here;
      paintTree();
      if (found !== null) {
        crumbs();
        paintRows(listing);
      }
      paintSelection();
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
$("actualizar").addEventListener("click", () => {
  painted = "";
  explore();
});
$("navegador").addEventListener("click", (e) => act(e.target, "", () => invoke("abrir_archivos")));
$("mostrar").addEventListener("click", (e) => act(e.target, "", () => invoke("mostrar_descarga")));
$("bandeja-boton").addEventListener("click", (e) =>
  act(e.target, "", () => invoke("bandeja", { encender: !state.bandeja })));
$("bandeja-abrir").addEventListener("click", (e) => act(e.target, "", () => invoke("abrir_bandeja")));
$("enviar").addEventListener("click", async (e) => {
  const button = e.target;
  const equipo = at.equipo;
  button.disabled = true;
  $("mostrar").hidden = true;
  const progress = new window.__TAURI__.core.Channel();
  progress.onmessage = (p) =>
    say(t("sending", { name: clean(p.nombre), done: bytes(p.hecho), total: bytes(p.total) }));
  try {
    const sent = await invoke("enviar", { equipo, progreso: progress });
    say(sent ? t("sent", { n: sent, device: clean(equipo) }) : "");
  } catch (err) {
    say(String(err), true);
  }
  button.disabled = false;
});
$("desmarcar").addEventListener("click", () => {
  marked.clear();
  painted = "";
  explore();
});
$("cancelar").addEventListener("click", () => invoke("cancelar_descarga"));
$("bajar-varios").addEventListener("click", async () => {
  const names = (kind) => Array.from(marked).filter((k) => k[0] === kind).map((k) => k.slice(2));
  const args = { equipo: at.equipo, carpeta: at.carpeta, base: at.ruta, carpetas: names("d"), archivos: names("f") };
  const progress = new window.__TAURI__.core.Channel();
  progress.onmessage = (p) => {
    say(t("downloadingMany", { n: p.n, total: p.total, name: clean(p.nombre) }));
    $("cancelar").hidden = false;
  };
  batch = true;
  paintSelection();
  $("mostrar").hidden = true;
  try {
    const r = await invoke("descargar_varios", Object.assign({ progreso: progress }, args));
    if (r) {
      say(t("downloadedMany", { done: r.hechos, skipped: r.saltados, failed: r.fallidos, path: clean(r.carpeta) })
        + (r.error ? " " + clean(r.error) : ""), r.fallidos > 0);
    } else say("");
  } catch (e) {
    say(String(e), true);
  }
  $("cancelar").hidden = true;
  batch = false;
  paintSelection();
});
let typing;
$("q").addEventListener("input", () => {
  clearTimeout(typing);
  typing = setTimeout(explore, 200);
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
setInterval(explore, 10000);

for (const input of document.querySelectorAll("#ajustes input")) {
  input.addEventListener("change", async () => {
    const value = (name) => document.querySelector("input[name=" + name + "]:checked").value;
    await act(input, "", () => invoke("ajustes", { idioma: value("idioma"), tema: value("tema") }));
    input.focus();
  });
}

darkSystem.addListener(paintTheme);
say("");
refresh();
setInterval(refresh, 2000);
