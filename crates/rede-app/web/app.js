"use strict";
// Todo texto que venga de fuera (nombres de la red, errores) se pone con textContent.
const invoke = window.__TAURI__.core.invoke;
const $ = (id) => document.getElementById(id);
let last = "";
let state = null;
let openedPairing = false;
let settingsOpen = false;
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
  $("ajustes-boton").textContent = t(settingsOpen ? "back" : "settings");
}

function say(text, isError) {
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

function showView(s) {
  const first = s.primera_vez && !s.windows;
  $("ajustes").hidden = !settingsOpen;
  $("inicio").hidden = settingsOpen || !first;
  $("principal").hidden = settingsOpen || first;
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

  list("carpetas", s.carpetas, t("noFolders"), ([name, path]) => [
    name,
    path,
    confirmButton(t("stopSharing"), t("confirm"), (b) =>
      act(b, "", () => invoke("quitar_carpeta", { nombre: name }))),
  ]);

  status("agente-estado", s.agente);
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

  $("hub-caja").hidden = s.windows;
  status("hub-estado", s.hub);
  toggle("hub-boton", s.hub, t("theHub"));
  $("hub-boton").disabled = false;
  $("hub-panel").hidden = !s.hub.instalado;
  // Con el hub puesto, la casilla dice cómo está de verdad.
  if (s.hub.instalado && !s.windows) $("red").checked = s.red;
  list("direcciones", s.direcciones, t("noNetwork"), (url) => [
    url,
    t(url.includes("//localhost:") ? "onThisDevice" : "onOthers"),
  ]);
  list("equipos", s.equipos, t("noDevices"), (name) => [
    name,
    "",
    confirmButton(t("forget"), t("confirm"), (b) => act(b, "", () => invoke("olvidar", { nombre: name }))),
  ]);
}

async function refresh() {
  try {
    const s = await invoke("estado");
    const text = JSON.stringify(s);
    // Redibujar solo si algo cambia: si no, un clic podría caer en un botón recién sustituido.
    if (text !== last) {
      last = text;
      state = s;
      render(s);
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

$("ajustes-boton").addEventListener("click", () => {
  if (!state) return;
  settingsOpen = !settingsOpen;
  translate();
  $("resumen").textContent = summary(state);
  showView(state);
  // El foco va con la vista, para quien usa teclado o lector de pantalla.
  if (settingsOpen) document.querySelector("#ajustes input:checked").focus();
});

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
