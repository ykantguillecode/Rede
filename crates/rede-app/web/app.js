"use strict";
// Todo texto que venga de fuera (nombres de la red, errores) se pone con textContent.
const invoke = window.__TAURI__.core.invoke;
const $ = (id) => document.getElementById(id);
let last = "";
let state = null;

function say(text) {
  $("aviso").textContent = text;
}

// Ejecuta una orden, enseña lo que pase y refresca. `button` se bloquea mientras tanto.
async function act(button, busy, work) {
  button.disabled = true;
  say(busy);
  try {
    say((await work()) || "");
  } catch (e) {
    say(String(e));
  }
  button.disabled = false;
  last = "";
  await refresh();
}

function list(id, items, empty, label, action) {
  const ul = $(id);
  ul.textContent = "";
  for (const item of items) {
    const li = document.createElement("li");
    li.textContent = label(item);
    if (action) {
      const button = document.createElement("button");
      button.textContent = action.text;
      button.addEventListener("click", () => action.run(button, item));
      li.appendChild(button);
    }
    ul.appendChild(li);
  }
  if (!items.length) {
    const li = document.createElement("li");
    li.textContent = empty;
    ul.appendChild(li);
  }
}

function describe(role) {
  if (!role.instalado) return "Apagado.";
  if (role.en_marcha === null) return "Encendido (arranca solo al iniciar sesión).";
  return role.en_marcha
    ? "En marcha, y arranca solo al iniciar sesión."
    : "Instalado, pero no está en marcha.";
}

function render(s) {
  list("carpetas", s.carpetas, "Ninguna todavía.", (c) => c[0] + " — " + c[1], {
    text: "Dejar de compartir",
    run: (b, c) => act(b, "", () => invoke("quitar_carpeta", { nombre: c[0] })),
  });
  const paired = s.hub_emparejado
    ? "Emparejado con " + s.hub_emparejado + ". "
    : "Sin emparejar. ";
  const note = s.agente.instalado && s.mensaje_agente ? " Último aviso: " + s.mensaje_agente : "";
  $("agente-estado").textContent = paired + describe(s.agente) + note;
  $("agente-boton").textContent = s.agente.instalado ? "Apagar" : "Encender";
  $("agente-boton").disabled = !s.hub_emparejado && !s.agente.instalado;
  $("hub-caja").hidden = s.windows;
  $("hub-estado").textContent = describe(s.hub);
  $("hub-boton").textContent = s.hub.instalado ? "Apagar" : "Encender";
  $("hub-boton").disabled = false;
  $("hub-panel").hidden = !s.hub.instalado;
  list("direcciones", s.direcciones, "Sin red.", (d) => (d.includes("localhost") ? "En este equipo: " : "Desde otros (si es visible en la red): ") + d);
  list("equipos", s.equipos, "Ninguno.", (n) => n, {
    text: "Olvidar",
    run: (b, n) => act(b, "", () => invoke("olvidar", { nombre: n })),
  });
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
    say(String(e));
  }
}

$("anadir").addEventListener("click", (e) =>
  act(e.target, "", () => invoke("anadir_carpeta")));

for (const [button, rol] of [["agente-boton", "agent"], ["hub-boton", "hub"]]) {
  $(button).addEventListener("click", (e) => {
    const role = rol === "agent" ? state.agente : state.hub;
    const encender = !role.instalado;
    act(e.target, encender ? "Encendiendo…" : "Apagando…", () =>
      invoke("activar", { rol: rol, encender: encender, red: $("red").checked }));
  });
}

$("emparejar").addEventListener("submit", (e) => {
  e.preventDefault();
  const form = e.target;
  const data = {};
  for (const name of ["codigo", "huella", "direccion", "nombre"]) data[name] = form.elements[name].value;
  act(form.querySelector("button"), "Emparejando…", async () => {
    const name = await invoke("emparejar", data);
    form.reset();
    return "Emparejado como «" + name + "». Ya puedes encender el agente.";
  });
});

$("buscar").addEventListener("click", (e) =>
  act(e.target, "Buscando…", async () => {
    const hubs = await invoke("buscar");
    list("hubs", hubs, "No aparece ninguno.", (h) => h[0] + " — " + h[1]);
    return "Que aparezca un hub no significa que sea el tuyo: lo decide la huella.";
  }));

$("contrasena").addEventListener("submit", (e) => {
  e.preventDefault();
  const form = e.target;
  act(form.querySelector("button"), "Guardando…", async () => {
    await invoke("contrasena", { texto: form.elements.texto.value });
    form.reset();
    return "Contraseña guardada.";
  });
});

$("invitar").addEventListener("click", (e) =>
  act(e.target, "", async () => {
    const invite = await invoke("invitar");
    $("codigo").textContent = invite.codigo;
    $("huella").textContent = invite.huella;
    $("invitacion").hidden = false;
  }));

$("aqui").addEventListener("click", (e) =>
  act(e.target, "Emparejando…", async () => {
    const name = await invoke("emparejar_aqui");
    // El código que hubiera en pantalla ya no vale.
    $("invitacion").hidden = true;
    return "Emparejado como «" + name + "». Ya puedes encender el agente.";
  }));

refresh();
setInterval(refresh, 2000);
