//! El explorador de archivos de la app: entra en el hub con su contraseña, como la web, y navega y
//! descarga por las mismas rutas. La cookie vive solo en memoria y nunca llega a la ventana.

use crate::commands::local_addr;
use crate::llavero;
use crate::traslado::{Avance, Aviso, Cuenta, Parte};
use percent_encoding::percent_decode_str;
use rede_agent::batch;
use rede_agent::outbox::{self, Source};
use rede_agent::web::{self, Target};
use rede_core::config;
use rede_core::device::{self, Key};
use rede_core::i18n;
use rede_core::incoming::{clean_name, mark_downloaded, numbered, place};
use rede_core::path::safe_open;
use rede_core::protocol::{self, DeviceStatus, DeviceView, HubStatus, Status};
use rede_core::protocol::{FileEntry, Shares};
use rede_core::service::{self, Role};
use rede_core::tr;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::ipc::Channel;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;

type Answer<T> = Result<T, String>;

/// Tope de la lista de equipos o de archivos de uno: son solo nombres y tamaños.
const MAX_JSON: usize = 64 << 20;
/// Lo que se dibuja de una carpeta; el resto se cuenta.
/// Archivos que se bajan de una vez.
const BATCH_MAX: usize = 10_000;
const SEARCH_MAX: usize = 200;
const SHOW_MAX: usize = 500;
/// Lo que dura una lista de archivos antes de volver a pedirla.
const FRESH: Duration = Duration::from_secs(5);
/// Archivos que viajan a la vez. El agente admite cuatro subidas: queda una para el visor.
const DOWNLOADS: usize = 3;
/// Tramos a la vez de un archivo grande, si se ha pedido: queda una plaza del agente para otra cosa.
const WAYS: usize = 3;
/// A partir de este tamaño compensa intentar bajarlo del equipo que lo tiene sin pasar por el hub.
const DIRECT_FROM: u64 = 16 << 20;
/// Envíos a la vez: lo que admiten también los hubs y agentes anteriores.
const SENDS: usize = 2;

#[derive(Default)]
pub struct Sesion {
    entrada: Mutex<Option<Entrada>>,
    /// Operación -> carpeta donde ha dejado lo bajado.
    ultima: Mutex<HashMap<u32, PathBuf>>,
    /// Las transferencias en marcha, para poder pararlas.
    enmarcha: Mutex<HashMap<u32, tokio::task::AbortHandle>>,
    /// Lo último que se ha soltado sobre la ventana. Las rutas las da el sistema, nunca la ventana web.
    soltado: Mutex<Vec<PathBuf>>,
    /// Lo pedido desde un menú (`send`/`share`), a la espera de que se confirme en la ventana.
    pedido: Mutex<Pedido>,
}

#[derive(Default)]
struct Pedido {
    enviar: Vec<PathBuf>,
    compartir: Vec<PathBuf>,
}

/// `send <rutas>` o `share <carpetas>`: `true` para compartir. Nada más es un pedido.
pub fn argumentos(
    args: impl IntoIterator<Item = OsString>,
    cwd: &Path,
) -> Option<(bool, Vec<PathBuf>)> {
    let mut args = args.into_iter();
    let share = match args.next()?.to_str()? {
        "send" => false,
        "share" => true,
        _ => return None,
    };
    let mut args = args.peekable();
    // Tras `--` todo son rutas, aunque empiecen por guion.
    args.next_if(|a| a == "--");
    let paths = args.map(|arg| {
        // Nemo los da como URI.
        let uri = arg.to_str().and_then(|a| a.strip_prefix("file://"));
        match uri.and_then(|u| percent_decode_str(u).decode_utf8().ok()) {
            Some(path) => PathBuf::from(path.into_owned()),
            None => cwd.join(arg),
        }
    });
    Some((share, paths.take(DROP_MAX).collect()))
}

/// Cuántos elementos se aceptan en un solo arrastre.
const DROP_MAX: usize = 1000;

impl Sesion {
    fn retener(&self, paths: Vec<PathBuf>) {
        if let Ok(mut slot) = self.soltado.lock() {
            *slot = paths;
        }
    }

    /// Se acumula: Windows abre un proceso por cada archivo marcado.
    pub fn pedir(&self, compartir: bool, paths: Vec<PathBuf>) {
        if let Ok(mut pedido) = self.pedido.lock() {
            let list = if compartir {
                &mut pedido.compartir
            } else {
                &mut pedido.enviar
            };
            for path in paths {
                if list.len() < DROP_MAX && !list.contains(&path) {
                    list.push(path);
                }
            }
        }
    }

    /// Los `n` primeros, que son los que la ventana ha enseñado; lo llegado después se queda.
    pub fn confirmado(&self, compartir: bool, n: usize) -> Vec<PathBuf> {
        let Ok(mut pedido) = self.pedido.lock() else {
            return Vec::new();
        };
        let list = if compartir {
            &mut pedido.compartir
        } else {
            &mut pedido.enviar
        };
        let n = n.min(list.len());
        list.drain(..n).collect()
    }

    /// Lo soltado, una sola vez.
    pub fn soltado(&self) -> Vec<PathBuf> {
        self.soltado
            .lock()
            .map(|mut s| std::mem::take(&mut *s))
            .unwrap_or_default()
    }
}

#[derive(Serialize, Clone)]
struct Arrastre {
    fase: &'static str,
    x: f64,
    y: f64,
    n: usize,
}

/// Cuenta a la ventana por dónde va un arrastre de archivos (en píxeles de la página).
pub fn arrastre(app: &AppHandle, label: &str, event: &tauri::DragDropEvent) {
    use tauri::{Emitter, Manager};
    let scale = app
        .get_webview_window(label)
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let (fase, position, n) = match event {
        tauri::DragDropEvent::Enter { paths, position } => ("entra", Some(position), paths.len()),
        tauri::DragDropEvent::Over { position } => ("sobre", Some(position), 0),
        tauri::DragDropEvent::Drop { paths, position } => {
            app.state::<Sesion>()
                .retener(paths.iter().take(DROP_MAX).cloned().collect());
            ("suelta", Some(position), paths.len())
        }
        tauri::DragDropEvent::Leave => ("sale", None, 0),
        _ => return,
    };
    let (x, y) = position.map_or((0.0, 0.0), |p| (p.x / scale, p.y / scale));
    // Cada ventana con su nombre de evento: un `listen` de la página oye los de todas.
    let _ = app.emit(&format!("arrastre-{label}"), Arrastre { fase, x, y, n });
}

#[derive(Clone)]
pub(crate) struct Entrada {
    pub(crate) target: Target,
    pub(crate) cookie: String,
    /// Equipo -> (cuándo se pidió, huella de entonces, su lista).
    cache: HashMap<String, (Instant, String, Arc<Shares>)>,
    /// La huella actual de la lista de cada equipo, según el hub.
    huellas: HashMap<String, String>,
}

/// El hub de este equipo si hace de hub; si no, aquel con el que está emparejado.
pub fn destino() -> io::Result<Option<Target>> {
    let home = config::rede_home()?;
    if service::installed(Role::Hub)
        && let Ok(pin) = rede_hub::tls::pin(&home)
    {
        return Ok(Some(Target {
            addr: local_addr(),
            pin,
        }));
    }
    if !device::paired(&home) {
        return Ok(None);
    }
    let key = Key::load(&home)?;
    Ok(Some(Target {
        pin: key.pin()?,
        addr: key.hub,
    }))
}

fn not_signed_in() -> String {
    tr!("sign in again", "vuelve a entrar")
}

impl Sesion {
    pub(crate) fn current(&self) -> Option<Entrada> {
        self.entrada.lock().ok()?.clone()
    }

    fn set(&self, entrada: Option<Entrada>) {
        if let Ok(mut slot) = self.entrada.lock() {
            *slot = entrada;
        }
    }

    /// Una sesión caducada se olvida, para que la ventana vuelva a pedir la contraseña.
    pub(crate) fn failed(&self, e: io::Error) -> String {
        if e.kind() == ErrorKind::PermissionDenied {
            self.set(None);
        }
        e.to_string()
    }
}

fn current_target() -> Answer<Target> {
    destino().map_err(|e| e.to_string())?.ok_or_else(|| {
        tr!(
            "pair this device with a hub first",
            "primero empareja este equipo con un hub"
        )
    })
}

async fn open_session(sesion: &Sesion, target: Target, clave: &str) -> io::Result<()> {
    let cookie = web::login(&target, clave).await?;
    sesion.set(Some(Entrada {
        target,
        cookie,
        cache: HashMap::new(),
        huellas: HashMap::new(),
    }));
    Ok(())
}

/// El llavero espera (puede pedir desbloquearse): en otro hilo.
async fn keychain<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Answer<T> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())
}

/// Devuelve un aviso si se ha entrado pero no se ha podido recordar la contraseña.
#[tauri::command]
pub async fn entrar(sesion: State<'_, Sesion>, clave: String, recordar: bool) -> Answer<String> {
    let target = current_target()?;
    let pin = target.pin;
    open_session(&sesion, target, &clave)
        .await
        .map_err(|e| e.to_string())?;
    if !recordar {
        keychain(move || llavero::forget(&pin)).await?;
        return Ok(String::new());
    }
    let saved = keychain(move || llavero::save(&pin, &clave)).await?;
    Ok(saved.map_or_else(
        |e| {
            tr!(
                "Signed in, but the password could not be saved: {e}",
                "Has entrado, pero no he podido guardar la contraseña: {e}"
            )
        },
        |()| String::new(),
    ))
}

/// Entra con la contraseña recordada, si la hay. `false`: hay que pedirla.
#[tauri::command]
pub async fn entrar_guardada(sesion: State<'_, Sesion>) -> Answer<bool> {
    let Ok(target) = current_target() else {
        return Ok(false);
    };
    let pin = target.pin;
    let Some(clave) = keychain(move || llavero::read(&pin)).await? else {
        return Ok(false);
    };
    match open_session(&sesion, target, &clave).await {
        Ok(()) => Ok(true),
        Err(e) => {
            // La han cambiado en el hub: la guardada ya no vale.
            if e.kind() == ErrorKind::PermissionDenied {
                keychain(move || llavero::forget(&pin)).await?;
            }
            Err(e.to_string())
        }
    }
}

/// Salir también olvida la contraseña recordada: si no, se volvería a entrar solo.
#[tauri::command]
pub async fn salir(sesion: State<'_, Sesion>) -> Answer<()> {
    if let Some(entrada) = sesion.current() {
        // Primero se olvida: si no, el repintado podría volver a entrar mientras tanto.
        let pin = entrada.target.pin;
        keychain(move || llavero::forget(&pin)).await?;
        sesion.set(None);
        // Si el hub no contesta, aquí la sesión ya está olvidada.
        let _ = web::logout(&entrada.target, &entrada.cookie).await;
    }
    Ok(())
}

#[derive(Serialize)]
pub struct EquipoVista {
    nombre: String,
    conectado: bool,
    visto: u64,
    /// Conectado y aceptando archivos.
    recibe: bool,
    carpetas: BTreeMap<String, usize>,
    /// Es el mismo equipo que el hub.
    en_hub: bool,
    /// `None` con un hub anterior a la 0.6.0, igual que lo de abajo.
    detalle: Option<Detalle>,
}

#[derive(Serialize)]
pub struct Detalle {
    estado: protocol::Presence,
    version: Option<String>,
    sistema: Option<String>,
    latencia: Option<u32>,
    libre: Option<u64>,
    encendido: Option<u64>,
    cola: Option<u32>,
    historial: Vec<(u64, bool)>,
}

#[derive(Serialize)]
pub struct Red {
    equipos: Vec<EquipoVista>,
    hub: Option<HubStatus>,
}

fn vista(d: DeviceView, detalle: Option<Detalle>) -> EquipoVista {
    EquipoVista {
        nombre: d.name,
        conectado: d.online,
        visto: d.last_seen,
        recibe: d.inbox,
        carpetas: d.shares,
        en_hub: d.on_hub,
        detalle,
    }
}

fn detallado(d: DeviceStatus) -> EquipoVista {
    let (info, stats) = (d.info, d.stats);
    let detalle = Detalle {
        estado: d.state,
        version: info.as_ref().map(|i| i.version.clone()),
        sistema: info.map(|i| format!("{} {}", i.os, i.arch)),
        latencia: d.latency_ms,
        libre: stats.as_ref().and_then(|s| s.free_inbox),
        encendido: stats.as_ref().map(|s| s.uptime),
        cola: stats.map(|s| s.queued),
        historial: d.history,
    };
    vista(d.device, Some(detalle))
}

/// `None`: no hay sesión y hay que pedir la contraseña.
#[tauri::command]
pub async fn equipos_hub(sesion: State<'_, Sesion>) -> Answer<Option<Red>> {
    let Some(entrada) = sesion.current() else {
        return Ok(None);
    };
    // Si el equipo cambió de hub, la sesión del anterior no sirve.
    let now = destino().map_err(|e| e.to_string())?;
    if now.is_none_or(|t| t.pin != entrada.target.pin) {
        sesion.set(None);
        return Ok(None);
    }
    let (target, cookie) = (&entrada.target, &entrada.cookie);
    let status: io::Result<Status> =
        web::get_json(target, cookie, protocol::STATUS_PATH, MAX_JSON).await;
    let read = match status {
        Ok(s) => Ok((s.devices, Some(s.hub))),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => Err(e),
        // Un hub anterior no tiene el monitor: la lista de siempre.
        Err(_) => {
            web::get_json::<Vec<DeviceView>>(target, cookie, protocol::DEVICES_PATH, MAX_JSON)
                .await
                .map(|list| {
                    let list = list.into_iter().map(|device| DeviceStatus {
                        state: protocol::Presence::Off,
                        device,
                        info: None,
                        stats: None,
                        latency_ms: None,
                        wake: false,
                        history: Vec::new(),
                    });
                    (list.collect(), None)
                })
        }
    };
    let (devices, hub) = match read {
        Ok(r) => r,
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            sesion.set(None);
            return Ok(None);
        }
        Err(e) => return Err(e.to_string()),
    };
    if let Ok(mut slot) = sesion.entrada.lock()
        && let Some(e) = slot.as_mut()
    {
        e.huellas = devices
            .iter()
            .map(|d| (d.device.name.clone(), d.device.hash.clone()))
            .collect();
    }
    let equipos = devices
        .into_iter()
        .map(|d| match hub {
            Some(_) => detallado(d),
            None => vista(d.device, None),
        })
        .collect();
    Ok(Some(Red { equipos, hub }))
}

#[derive(Serialize, Debug, PartialEq)]
pub struct Listado {
    /// (nombre, archivos que tiene dentro)
    carpetas: Vec<(String, usize)>,
    /// (nombre, tamaño, fecha)
    archivos: Vec<(String, u64, i64)>,
    /// Los que no caben en la lista.
    resto: usize,
}

/// Lo que hay justo dentro de `dir` ("" es la raíz de la carpeta compartida).
fn hijos(files: &[FileEntry], dir: &str) -> Listado {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut folders = BTreeMap::<&str, usize>::new();
    let mut here = Vec::new();
    for f in files {
        let Some(rest) = f.path.strip_prefix(&prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((folder, _)) => *folders.entry(folder).or_default() += 1,
            None => here.push((rest.to_owned(), f.size, f.mtime)),
        }
    }
    here.sort();
    let total = folders.len() + here.len();
    let carpetas: Vec<_> = folders
        .into_iter()
        .take(SHOW_MAX)
        .map(|(n, c)| (n.to_owned(), c))
        .collect();
    here.truncate(SHOW_MAX - carpetas.len());
    Listado {
        resto: total - carpetas.len() - here.len(),
        carpetas,
        archivos: here,
    }
}

/// La lista de archivos de un equipo, de la caché si es reciente.
async fn shares_of(sesion: &Sesion, equipo: &str) -> Answer<Arc<Shares>> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    let hash = entrada.huellas.get(equipo).cloned().unwrap_or_default();
    // La lista puede pesar megas: solo se vuelve a pedir cuando cambia. Sin huella (hub antiguo),
    // cada pocos segundos.
    let cached = entrada.cache.get(equipo).filter(|(at, of, _)| {
        if hash.is_empty() {
            at.elapsed() < FRESH
        } else {
            *of == hash
        }
    });
    if let Some((_, _, shares)) = cached {
        return Ok(shares.clone());
    }
    let path = format!("{}/{}", protocol::FILES_PATH, web::encode(equipo));
    let shares: Shares = web::get_json(&entrada.target, &entrada.cookie, &path, MAX_JSON)
        .await
        .map_err(|e| sesion.failed(e))?;
    let shares = Arc::new(shares);
    if let Ok(mut slot) = sesion.entrada.lock()
        && let Some(e) = slot.as_mut()
    {
        e.cache
            .insert(equipo.to_owned(), (Instant::now(), hash, shares.clone()));
    }
    Ok(shares)
}

#[derive(Serialize, Debug, PartialEq, Default)]
pub struct Aciertos {
    /// (equipo, carpeta, ruta, tamaño, fecha)
    lista: Vec<(String, String, String, u64, i64)>,
    total: usize,
    /// Al buscar en el contenido: equipos en los que no se ha podido mirar.
    sin_mirar: Vec<String>,
    /// La lista ya viene por relevancia: no reordenar.
    ordenado: bool,
}

/// Añade a `found` los archivos de un equipo cuya ruta contiene `needle` (ya plegada).
fn matches(found: &mut Aciertos, equipo: &str, shares: &Shares, needle: &str) {
    for (carpeta, files) in shares {
        for f in files
            .iter()
            .filter(|f| rede_core::text::fold(&f.path).contains(needle))
        {
            found.total += 1;
            if found.lista.len() < SEARCH_MAX {
                found.lista.push((
                    equipo.to_owned(),
                    carpeta.clone(),
                    f.path.clone(),
                    f.size,
                    f.mtime,
                ));
            }
        }
    }
}

/// Busca por nombre en todos los equipos.
#[tauri::command]
pub async fn buscar_archivos(
    sesion: State<'_, Sesion>,
    equipos: Vec<String>,
    texto: String,
) -> Answer<Aciertos> {
    let needle = rede_core::text::fold(texto.trim());
    let mut found = Aciertos::default();
    if needle.chars().count() < 2 {
        return Ok(found);
    }
    for equipo in equipos {
        let shares = shares_of(&sesion, &equipo).await?;
        matches(&mut found, &equipo, &shares, &needle);
    }
    Ok(found)
}

/// Busca dentro de los archivos: lo hace el hub, preguntando a cada equipo.
#[tauri::command]
pub async fn buscar_contenido(sesion: State<'_, Sesion>, texto: String) -> Answer<Aciertos> {
    if rede_core::text::terms(&texto).is_empty() {
        return Ok(Aciertos::default());
    }
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    let path = format!("{}?q={}", protocol::SEARCH_PATH, web::encode(&texto));
    let found: protocol::SearchResults =
        web::get_json(&entrada.target, &entrada.cookie, &path, MAX_JSON)
            .await
            .map_err(|e| sesion.failed(e))?;
    let lista: Vec<_> = found
        .hits
        .into_iter()
        .map(|h| (h.device, h.share, h.path, h.size, h.mtime))
        .collect();
    Ok(Aciertos {
        total: lista.len(),
        lista,
        sin_mirar: found.skipped,
        ordenado: true,
    })
}

#[tauri::command]
pub async fn notas(sesion: State<'_, Sesion>) -> Answer<Vec<protocol::Note>> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    web::get_json(
        &entrada.target,
        &entrada.cookie,
        protocol::NOTES_PATH,
        MAX_JSON,
    )
    .await
    .map_err(|e| sesion.failed(e))
}

#[tauri::command]
pub async fn nota_enviar(sesion: State<'_, Sesion>, texto: String) -> Answer<()> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    web::add_note(&entrada.target, &entrada.cookie, texto)
        .await
        .map_err(|e| sesion.failed(e))
}

#[tauri::command]
pub async fn nota_borrar(sesion: State<'_, Sesion>, id: u64) -> Answer<()> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    web::remove_note(&entrada.target, &entrada.cookie, id)
        .await
        .map_err(|e| sesion.failed(e))
}

#[tauri::command]
pub async fn listar(
    sesion: State<'_, Sesion>,
    equipo: String,
    carpeta: String,
    ruta: String,
) -> Answer<Listado> {
    let shares = shares_of(&sesion, &equipo).await?;
    Ok(hijos(
        shares.get(&carpeta).map_or(&[][..], Vec::as_slice),
        &ruta,
    ))
}

/// El nombre que se propone al guardar. Viene de otro equipo: sin separadores de ruta, sin letras
/// que den la vuelta al texto (para disfrazar la extensión) y sin convertirlo en oculto.
/// Pregunta dónde guardar y descarga. `None`: se canceló al elegir.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn descargar(
    app: AppHandle,
    sesion: State<'_, Sesion>,
    equipo: String,
    carpeta: String,
    ruta: String,
    tam: u64,
    id: u32,
    progreso: Channel<Avance>,
) -> Answer<Option<Resumen>> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    let name = clean_name(ruta.rsplit('/').next().unwrap_or_default());
    let proposed = name.clone();
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog()
            .file()
            .set_file_name(proposed)
            .blocking_save_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(to) = picked else {
        return Ok(None);
    };
    let to = to.into_path().map_err(|e| e.to_string())?;
    if let Ok(mut last) = sesion.ultima.lock()
        && let Some(dir) = to.parent()
    {
        last.insert(id, dir.to_path_buf());
    }
    let url = download_path(&equipo, &carpeta, &ruta);
    let summary = Resumen {
        carpeta: config::display_path(&to),
        ..Resumen::default()
    };
    let pieza = Pieza {
        rel: name,
        size: tam,
        origen: Origen::Hub(url),
    };
    let parts = config::rede_home().is_ok_and(|home| i18n::load(&home).parts);
    let ways = if parts { WAYS } else { 1 };
    let done = transferir(
        &sesion,
        id,
        vec![pieza],
        1,
        progreso,
        summary,
        move |p, c| {
            let (entrada, to) = (entrada.clone(), to.clone());
            async move {
                let Origen::Hub(url) = &p.origen else {
                    return Err(io::Error::from(ErrorKind::InvalidInput));
                };
                let mut parte = Parte::new(c.clone(), &p.rel);
                traer(&entrada, url, &to, p.size, ways, c, |n| parte.lleva(n)).await?;
                parte.lista();
                mark_downloaded(&to);
                Ok(true)
            }
        },
    )
    .await;
    Ok(Some(done))
}

pub(crate) fn download_path(equipo: &str, carpeta: &str, ruta: &str) -> String {
    let mut url = format!(
        "{}/{}/{}",
        protocol::DOWNLOAD_PATH,
        web::encode(equipo),
        web::encode(carpeta)
    );
    for part in ruta.split('/') {
        url.push('/');
        url.push_str(&web::encode(part));
    }
    url
}

/// Lo elegido dentro de `base` ("" es la raíz): (ruta en el equipo, ruta a crear aquí, tamaño).
fn seleccion<'a>(
    files: &'a [FileEntry],
    base: &str,
    carpetas: &[String],
    archivos: &[String],
    todo: bool,
) -> Vec<(&'a str, &'a str, u64)> {
    files
        .iter()
        .filter_map(|f| {
            let rest = if base.is_empty() {
                f.path.as_str()
            } else {
                f.path.strip_prefix(base)?.strip_prefix('/')?
            };
            let chosen = todo
                || match rest.split_once('/') {
                    Some((folder, _)) => carpetas.iter().any(|c| c == folder),
                    None => archivos.iter().any(|a| a == rest),
                };
            chosen.then_some((f.path.as_str(), rest, f.size))
        })
        .collect()
}

/// Crea dentro de `root` las carpetas de `rel` y devuelve dónde va el archivo y con qué nombre.
/// Los nombres vienen de otro equipo: se limpian, y no se entra por ningún enlace.
fn local_dir(root: &Path, rel: &str) -> io::Result<(PathBuf, String)> {
    let mut parts: Vec<&str> = rel.split('/').collect();
    let name = clean_name(parts.pop().unwrap_or_default());
    let mut dir = root.to_path_buf();
    for part in parts {
        dir.push(clean_name(part));
        match std::fs::create_dir(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if !std::fs::symlink_metadata(&dir)?.is_dir() {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        format!("{} is not a folder", dir.display()),
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok((dir, name))
}

#[derive(Serialize, Default)]
pub struct Resumen {
    hechos: usize,
    saltados: usize,
    fallidos: usize,
    sin_comprobar: usize,
    /// El primer fallo.
    error: String,
    carpeta: String,
    cancelado: bool,
    /// Apuntados para cuando el otro equipo pueda recibirlos.
    en_espera: usize,
    #[serde(skip)]
    sin_sesion: bool,
}

#[derive(Clone)]
enum Origen {
    /// Un archivo de este equipo.
    Local(PathBuf),
    /// Uno de dentro de una carpeta que se envía: (carpeta, ruta dentro).
    Carpeta(PathBuf, String),
    /// La dirección de descarga en el hub.
    Hub(String),
}

/// Un archivo de una operación: `rel` es la ruta que se crea aquí o el nombre que tendrá allí.
#[derive(Clone)]
struct Pieza {
    rel: String,
    size: u64,
    origen: Origen,
}

/// Un error del disco de este equipo no es «sin sesión» ni «apagado»: no debe parar el lote.
fn local(e: io::Error) -> io::Error {
    if e.raw_os_error().is_some() {
        io::Error::other(e.to_string())
    } else {
        e
    }
}

/// Hace `work` con cada pieza, `width` a la vez, avisando a la ventana. Se puede parar con
/// `cancelar(id)`: lo terminado se queda y una bajada a medias se reanudará.
async fn transferir<F, Fut>(
    sesion: &Sesion,
    id: u32,
    piezas: Vec<Pieza>,
    width: usize,
    canal: Channel<Avance>,
    summary: Resumen,
    work: F,
) -> Resumen
where
    F: Fn(Pieza, Arc<Cuenta>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = io::Result<bool>> + Send + 'static,
{
    let total = piezas.iter().map(|p| p.size).sum();
    let cuenta = Cuenta::new(piezas.len(), total);
    let done = Arc::new(Mutex::new(summary));
    let tally = done.clone();
    let counts = cuenta.clone();
    let task = tauri::async_runtime::spawn(async move {
        let _aviso = Aviso::new(cuenta.clone(), canal);
        let one = |p: Pieza| {
            let task = work(p, cuenta.clone());
            async move { task.await.map_err(local) }
        };
        let left = batch::run(piezas, width, &batch::WAITS, one, |p, result| {
            cuenta.terminado(p.size, result.is_ok());
            let Ok(mut tally) = tally.lock() else { return };
            match result {
                Ok(true) => tally.hechos += 1,
                Ok(false) => tally.saltados += 1,
                Err(e) => {
                    tally.fallidos += 1;
                    tally.sin_sesion |= e.kind() == ErrorKind::PermissionDenied;
                    if tally.error.is_empty() {
                        tally.error = format!("{}: {e}", p.rel);
                    }
                }
            }
        })
        .await;
        if let Ok(mut tally) = tally.lock() {
            tally.fallidos += left;
        }
    });
    if let Ok(mut slot) = sesion.enmarcha.lock() {
        slot.insert(id, task.inner().abort_handle());
    }
    let cancelled = task.await.is_err();
    if let Ok(mut slot) = sesion.enmarcha.lock() {
        slot.remove(&id);
    }
    let mut summary = done
        .lock()
        .map(|mut r| std::mem::take(&mut *r))
        .unwrap_or_default();
    summary.cancelado = cancelled;
    summary.sin_comprobar = counts.cuantos_sin_comprobar();
    if summary.sin_sesion {
        sesion.set(None);
    }
    summary
}

/// Descarga de `url`: los grandes, del equipo que los tiene si se puede.
async fn traer(
    entrada: &Entrada,
    url: &str,
    to: &Path,
    size: u64,
    ways: usize,
    cuenta: Arc<Cuenta>,
    progress: impl FnMut(u64),
) -> io::Result<()> {
    let (target, cookie) = (&entrada.target, &entrada.cookie);
    let note = |done: web::Downloaded| {
        if !done.verified {
            cuenta.sin_comprobar();
        }
    };
    if size < DIRECT_FROM || !cuenta.probar_directo() {
        return web::download_ranges(target, cookie, url, to, size, ways, progress, None)
            .await
            .map(note);
    }
    let mut reached = false;
    let mut told = || {
        reached = true;
        cuenta.directa();
    };
    let told: Option<&mut (dyn FnMut() + Send)> = Some(&mut told);
    let done = web::download_ranges(target, cookie, url, to, size, ways, progress, told).await;
    if !reached {
        cuenta.no_hay_directo();
    }
    done.map(note)
}

/// Baja un archivo a su sitio sin pisar nada. `false`: ya estaba.
async fn fetch_into(
    entrada: &Entrada,
    url: &str,
    root: &Path,
    rel: &str,
    size: u64,
    cuenta: Arc<Cuenta>,
) -> io::Result<bool> {
    let (dir, name) = local_dir(root, rel)?;
    // Con el mismo nombre y tamaño se comparan las huellas, también con las copias «nombre (n)»
    // de otras veces: si ninguna coincide, queda como una más. Si el otro equipo no sabe darlas, se
    // da por el mismo.
    let copies: Vec<PathBuf> = (1..1000)
        .map(|n| dir.join(numbered(&name, n)))
        .map_while(|path| Some((std::fs::symlink_metadata(&path).ok()?, path)))
        .filter(|(m, _)| m.is_file() && m.len() == size)
        .map(|(_, path)| path)
        .collect();
    if !copies.is_empty()
        && web::same_file(&entrada.target, &entrada.cookie, url, &copies, size).await?
            != Some(false)
    {
        cuenta.estaba(size);
        return Ok(false);
    }
    // Se baja a un nombre propio y fijo (así se reanuda) y se coloca sin pisar.
    let short: String = name.chars().take(40).collect();
    // Con la dirección entera resumida: dos archivos parecidos no comparten temporal.
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    let staging = dir.join(format!(".{short}-{:x}.rede", hasher.finish()));
    let mut parte = Parte::new(cuenta.clone(), rel);
    traer(entrada, url, &staging, size, 1, cuenta, |n| parte.lleva(n)).await?;
    mark_downloaded(&staging);
    place(&staging, &dir, &name)?;
    parte.lista();
    Ok(true)
}

/// Lo marcado en `carpeta` de `equipo`, como piezas que hay que traer del hub.
#[allow(clippy::too_many_arguments)]
async fn marcadas(
    sesion: &Sesion,
    equipo: &str,
    carpeta: &str,
    base: &str,
    carpetas: &[String],
    archivos: &[String],
    todo: bool,
) -> Answer<Vec<Pieza>> {
    let shares = shares_of(sesion, equipo).await?;
    let files = shares.get(carpeta).map_or(&[][..], Vec::as_slice);
    let chosen: Vec<Pieza> = seleccion(files, base, carpetas, archivos, todo)
        .into_iter()
        .map(|(path, rel, size)| Pieza {
            rel: rel.to_owned(),
            size,
            origen: Origen::Hub(download_path(equipo, carpeta, path)),
        })
        .collect();
    too_many(chosen.len())?;
    Ok(chosen)
}

fn too_many(files: usize) -> Answer<()> {
    if files > BATCH_MAX {
        return Err(tr!(
            "more than {BATCH_MAX} files: choose fewer",
            "más de {BATCH_MAX} archivos: elige menos"
        ));
    }
    Ok(())
}

/// Descarga lo marcado (archivos y carpetas enteras) a una carpeta que se elige. `None`: cancelado.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn descargar_varios(
    app: AppHandle,
    sesion: State<'_, Sesion>,
    equipo: String,
    carpeta: String,
    base: String,
    carpetas: Vec<String>,
    archivos: Vec<String>,
    // Todo lo que hay bajo `base`, también lo que la lista no llega a enseñar.
    todo: bool,
    id: u32,
    progreso: Channel<Avance>,
) -> Answer<Option<Resumen>> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    let piezas = marcadas(
        &sesion, &equipo, &carpeta, &base, &carpetas, &archivos, todo,
    )
    .await?;
    let picked =
        tauri::async_runtime::spawn_blocking(move || app.dialog().file().blocking_pick_folder())
            .await
            .map_err(|e| e.to_string())?;
    let Some(to) = picked else {
        return Ok(None);
    };
    let root = to.into_path().map_err(|e| e.to_string())?;
    if let Ok(mut last) = sesion.ultima.lock() {
        last.insert(id, root.clone());
    }
    let summary = Resumen {
        carpeta: config::display_path(&root),
        ..Resumen::default()
    };
    let done = transferir(
        &sesion,
        id,
        piezas,
        DOWNLOADS,
        progreso,
        summary,
        move |p, c| {
            let (entrada, root) = (entrada.clone(), root.clone());
            async move {
                let Origen::Hub(url) = &p.origen else {
                    return Err(io::Error::from(ErrorKind::InvalidInput));
                };
                fetch_into(&entrada, url, &root, &p.rel, p.size, c).await
            }
        },
    )
    .await;
    Ok(Some(done))
}

#[tauri::command]
pub async fn cancelar(sesion: State<'_, Sesion>, id: u32) -> Answer<()> {
    if let Some(task) = sesion.enmarcha.lock().ok().and_then(|mut l| l.remove(&id)) {
        task.abort();
    }
    Ok(())
}

/// Lo que se va a enviar de este equipo, y cuántas cosas se saltan. De una carpeta va todo menos
/// lo oculto y los enlaces; quien recibe no la recrea (quien envía nunca elige ruta), así que la
/// ruta viaja en el nombre.
fn locales(paths: Vec<PathBuf>) -> (Vec<Pieza>, usize) {
    let (mut piezas, mut skipped) = (Vec::new(), 0);
    let name_of = |p: &Path| {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    };
    for path in paths {
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() => piezas.push(Pieza {
                rel: name_of(&path),
                size: m.len(),
                origen: Origen::Local(path),
            }),
            Ok(m) if m.is_dir() => match path
                .canonicalize()
                .and_then(|root| Ok((rede_agent::list_folder(&root)?, root)))
            {
                Ok((files, root)) => {
                    let folder = name_of(&path);
                    piezas.extend(files.into_iter().map(|(rel, size)| Pieza {
                        rel: flat(&format!("{folder}/{rel}")),
                        size,
                        origen: Origen::Carpeta(root.clone(), rel),
                    }));
                }
                Err(_) => skipped += 1,
            },
            _ => skipped += 1,
        }
    }
    (piezas, skipped)
}

/// `Fotos/2024/a.jpg` -> `Fotos - 2024 - a.jpg`.
fn flat(rel: &str) -> String {
    clean_name(&rel.replace('/', " - "))
}

/// Manda las piezas a `equipo`: las de este equipo, leyéndolas; las del hub, de paso.
async fn mandar(
    sesion: &Sesion,
    equipo: String,
    piezas: Vec<Pieza>,
    skipped: usize,
    id: u32,
    progreso: Channel<Avance>,
) -> Answer<Resumen> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    too_many(piezas.len())?;
    let mut summary = Resumen {
        saltados: skipped,
        ..Resumen::default()
    };
    let devices: Vec<DeviceView> = web::get_json(
        &entrada.target,
        &entrada.cookie,
        protocol::DEVICES_PATH,
        MAX_JSON,
    )
    .await
    .map_err(|e| sesion.failed(e))?;
    if devices
        .iter()
        .any(|d| d.name == equipo && !(d.online && d.inbox))
    {
        summary.en_espera = piezas.len();
        encolar(&entrada, &equipo, piezas)
            .await
            .map_err(|e| sesion.failed(e))?;
        return Ok(summary);
    }
    Ok(
        transferir(sesion, id, piezas, SENDS, progreso, summary, move |p, c| {
            let (entrada, equipo) = (entrada.clone(), equipo.clone());
            async move {
                let mut parte = Parte::new(c, &p.rel);
                let (target, cookie) = (&entrada.target, &entrada.cookie);
                let report = |n| parte.lleva(n);
                match &p.origen {
                    Origen::Local(from) => {
                        web::send_file_as(target, cookie, &equipo, from, &p.rel, report).await?
                    }
                    Origen::Carpeta(root, rel) => {
                        // Entre listarla y enviarla pueden haber cambiado un archivo por un enlace.
                        let (file, _) =
                            safe_open(root, rel).map_err(|e| io::Error::other(e.to_string()))?;
                        web::send_open(target, cookie, &equipo, file, &p.rel, report).await?
                    }
                    Origen::Hub(url) => {
                        web::forward(target, cookie, url, &equipo, &p.rel, report).await?
                    }
                };
                parte.lista();
                Ok(true)
            }
        })
        .await,
    )
}

/// `equipo` no puede recibir ahora: el agente de este lo mandará cuando pueda.
async fn encolar(entrada: &Entrada, equipo: &str, piezas: Vec<Pieza>) -> io::Result<()> {
    let mut new = Vec::new();
    for p in piezas {
        let source = match p.origen {
            Origen::Local(path) => Source::file(&path).map_err(local)?.0,
            Origen::Carpeta(root, rel) => Source::Folder { root, rel },
            Origen::Hub(_) => {
                return Err(io::Error::other(tr!(
                    "{equipo} is off or does not receive files: sending between other devices cannot wait, try again when it is on",
                    "{equipo} está apagado o no recibe archivos: enviar entre otros equipos no puede esperar, prueba cuando esté encendido"
                )));
            }
        };
        new.push(outbox::New {
            source,
            name: p.rel,
            size: p.size,
        });
    }
    let home = config::rede_home()?;
    outbox::queue(&home, &entrada.target, &entrada.cookie, equipo, new).await
}

/// Lo que este equipo tiene esperando.
#[tauri::command]
pub async fn en_espera() -> Answer<Vec<outbox::Item>> {
    tauri::async_runtime::spawn_blocking(|| config::rede_home().map(|h| outbox::list(&h)))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn cancelar_espera(id: String) -> Answer<()> {
    let home = config::rede_home().map_err(|e| e.to_string())?;
    outbox::cancel(&home, &id).await.map_err(|e| e.to_string())
}

/// Pregunta qué archivos (o carpetas) y los manda a `equipo`. `None`: no se eligió nada.
#[tauri::command]
pub async fn enviar(
    app: AppHandle,
    sesion: State<'_, Sesion>,
    equipo: String,
    carpetas: bool,
    id: u32,
    progreso: Channel<Avance>,
) -> Answer<Option<Resumen>> {
    sesion.current().ok_or_else(not_signed_in)?;
    let (piezas, skipped) = tauri::async_runtime::spawn_blocking(move || {
        let picker = app.dialog().file();
        let picked = if carpetas {
            picker.blocking_pick_folders()
        } else {
            picker.blocking_pick_files()
        };
        picked.map(|p| locales(p.into_iter().filter_map(|f| f.into_path().ok()).collect()))
    })
    .await
    .map_err(|e| e.to_string())?
    .unwrap_or_default();
    if piezas.is_empty() && skipped == 0 {
        return Ok(None);
    }
    mandar(&sesion, equipo, piezas, skipped, id, progreso)
        .await
        .map(Some)
}

/// Manda lo que se acaba de soltar sobre la ventana.
#[tauri::command]
pub async fn enviar_soltado(
    sesion: State<'_, Sesion>,
    equipo: String,
    id: u32,
    progreso: Channel<Avance>,
) -> Answer<Resumen> {
    let paths = sesion.soltado();
    let (piezas, skipped) = tauri::async_runtime::spawn_blocking(move || locales(paths))
        .await
        .map_err(|e| e.to_string())?;
    mandar(&sesion, equipo, piezas, skipped, id, progreso).await
}

#[derive(Serialize)]
pub struct Pendiente {
    enviar: Vec<String>,
    compartir: Vec<String>,
}

#[tauri::command]
pub fn pedido(sesion: State<'_, Sesion>) -> Pendiente {
    let show = |list: &[PathBuf]| list.iter().map(|p| p.display().to_string()).collect();
    sesion.pedido.lock().map_or_else(
        |_| Pendiente {
            enviar: Vec::new(),
            compartir: Vec::new(),
        },
        |p| Pendiente {
            enviar: show(&p.enviar),
            compartir: show(&p.compartir),
        },
    )
}

/// Confirmado en la ventana: manda a `equipo` los `n` primeros.
#[tauri::command]
pub async fn pedido_enviar(
    sesion: State<'_, Sesion>,
    equipo: String,
    n: usize,
    id: u32,
    progreso: Channel<Avance>,
) -> Answer<Resumen> {
    // Antes de sacar nada de la espera: sin sesión se puede volver a intentar.
    sesion.current().ok_or_else(not_signed_in)?;
    let paths = sesion.confirmado(false, n);
    let (piezas, skipped) = tauri::async_runtime::spawn_blocking(move || locales(paths))
        .await
        .map_err(|e| e.to_string())?;
    mandar(&sesion, equipo, piezas, skipped, id, progreso).await
}

#[tauri::command]
pub fn pedido_descartar(sesion: State<'_, Sesion>, compartir: bool, n: usize) {
    sesion.confirmado(compartir, n);
}

/// Manda a `destino` lo marcado en una carpeta de otro equipo.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn reenviar(
    sesion: State<'_, Sesion>,
    equipo: String,
    carpeta: String,
    base: String,
    carpetas: Vec<String>,
    archivos: Vec<String>,
    todo: bool,
    destino: String,
    id: u32,
    progreso: Channel<Avance>,
) -> Answer<Resumen> {
    let mut piezas = marcadas(
        &sesion, &equipo, &carpeta, &base, &carpetas, &archivos, todo,
    )
    .await?;
    for p in &mut piezas {
        p.rel = flat(&p.rel);
    }
    mandar(&sesion, destino, piezas, 0, id, progreso).await
}

/// Lo máximo que se lee de un archivo de texto para enseñarlo.
const TEXT_MAX: usize = 256 * 1024;

#[derive(Serialize)]
pub struct Texto {
    texto: String,
    truncado: bool,
}

/// El principio de un archivo de texto, para el visor. Va por aquí y no por `rede://` para no
/// depender de permisos entre orígenes en el navegador.
#[tauri::command]
pub async fn ver_texto(
    sesion: State<'_, Sesion>,
    equipo: String,
    carpeta: String,
    ruta: String,
) -> Answer<Texto> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    if !crate::visor::valid(&equipo, &carpeta, &ruta)
        || crate::visor::view_type(&ruta) != Some("text/plain; charset=utf-8")
    {
        return Err(tr!(
            "that file cannot be shown",
            "ese archivo no se puede mostrar"
        ));
    }
    let piece = web::fetch_piece(
        &entrada.target,
        &entrada.cookie,
        &download_path(&equipo, &carpeta, &ruta),
        &format!("bytes=0-{}", TEXT_MAX - 1),
        TEXT_MAX,
    )
    .await
    .map_err(|e| sesion.failed(e))?;
    let total = piece
        .content_range
        .as_deref()
        .and_then(|r| r.rsplit_once('/'))
        .and_then(|(_, t)| t.parse::<usize>().ok())
        .unwrap_or(piece.body.len());
    Ok(Texto {
        texto: String::from_utf8_lossy(&piece.body).into_owned(),
        truncado: total > piece.body.len(),
    })
}

/// Abre una carpeta o una dirección con lo que use el sistema.
pub fn abrir(what: &std::ffi::OsStr) -> io::Result<()> {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let mut child = std::process::Command::new(opener).arg(what).spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

/// Enseña la carpeta de la última descarga. Nunca abre el archivo, y la ventana no pasa rutas.
#[tauri::command]
pub async fn mostrar_descarga(sesion: State<'_, Sesion>, id: u32) -> Answer<()> {
    let last = sesion.ultima.lock().ok().and_then(|l| l.get(&id).cloned());
    match last {
        Some(dir) => abrir(dir.as_os_str()).map_err(|e| e.to_string()),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn los_argumentos_de_un_menu_son_rutas_tal_cual() {
        let cwd = Path::new("/casa");
        let parse = |a: &[&str]| argumentos(a.iter().map(OsString::from), cwd);
        let odd = [
            "a b",
            "it's \"q\"",
            "100%20",
            "ñandú",
            "-rf",
            "--",
            "$(x);y",
        ];
        let mut args = vec!["send", "--"];
        args.extend(odd);
        let (share, paths) = parse(&args).unwrap();
        assert!(!share);
        assert_eq!(paths, odd.map(|p| cwd.join(p)));
        let (share, paths) = parse(&["share", "file:///x/a%20b%25%22", "/y"]).unwrap();
        assert!(share);
        assert_eq!(paths, [Path::new("/x/a b%\""), Path::new("/y")]);
        assert!(parse(&["agent"]).is_none() && parse(&[]).is_none());
    }

    #[test]
    fn confirmar_no_incluye_lo_que_llego_despues() {
        let sesion = Sesion::default();
        sesion.pedir(false, vec!["/a".into()]);
        sesion.pedir(false, vec!["/a".into(), "/b".into()]);
        assert_eq!(sesion.confirmado(false, 1), [PathBuf::from("/a")]);
        assert_eq!(sesion.confirmado(false, 9), [PathBuf::from("/b")]);
        assert!(sesion.confirmado(true, 9).is_empty());
    }

    use super::*;

    #[test]
    fn solo_los_hijos_directos() {
        let file = |path: &str| FileEntry {
            path: path.into(),
            size: 1,
            mtime: 2,
        };
        let files = [
            file("a/b/c"),
            file("a/b/d"),
            file("a/e"),
            file("ab/f"),
            file("g"),
        ];
        let root = hijos(&files, "");
        assert_eq!(root.carpetas, [("a".into(), 3), ("ab".into(), 1)]);
        assert_eq!(root.archivos, [("g".into(), 1, 2)]);
        let a = hijos(&files, "a");
        assert_eq!(a.carpetas, [("b".into(), 2)]);
        assert_eq!(a.archivos, [("e".into(), 1, 2)]);
        let many: Vec<_> = (0..SHOW_MAX + 3).map(|i| file(&format!("{i}"))).collect();
        assert_eq!(hijos(&many, "").resto, 3);
    }

    #[test]
    fn busca_sin_tildes_ni_mayusculas_en_todos_los_equipos() {
        for text in ["Canción", "Cancio\u{301}n", "CANCIÓN"] {
            assert_eq!(rede_core::text::fold(text), "cancion");
        }
        let file = |path: String| FileEntry {
            path,
            size: 1,
            mtime: 2,
        };
        let mac = Shares::from([("m".into(), vec![file("Cancio\u{301}n.mp3".into())])]);
        let pc = Shares::from([(
            "d".into(),
            (0..300).map(|i| file(format!("x/canción {i}"))).collect(),
        )]);
        let mut found = Aciertos::default();
        matches(&mut found, "mac", &mac, "cancion");
        matches(&mut found, "pc", &pc, "cancion");
        assert_eq!((found.total, found.lista.len()), (301, SEARCH_MAX));
        assert_eq!(found.lista[0].0, "mac");
    }

    #[test]
    fn la_seleccion_no_se_sale_de_lo_marcado() {
        let file = |path: &str| FileEntry {
            path: path.into(),
            size: 1,
            mtime: 2,
        };
        let files = [
            file("x/a/1"),
            file("x/ab/2"),
            file("x/b"),
            file("x/c"),
            file("y/a/3"),
        ];
        let got = seleccion(&files, "x", &["a".into()], &["b".into()], false);
        assert_eq!(got, [("x/a/1", "a/1", 1), ("x/b", "b", 1)]);
        assert_eq!(seleccion(&files, "", &["y".into()], &[], false).len(), 1);
        assert_eq!(seleccion(&files, "x", &[], &[], true).len(), 4);
    }

    #[test]
    fn una_carpeta_enviada_no_lleva_rutas() {
        let t = tempfile::tempdir().unwrap();
        let photos = t.path().join("Fotos");
        std::fs::create_dir_all(photos.join("2024")).unwrap();
        std::fs::write(photos.join("2024/a.jpg"), "xx").unwrap();
        std::fs::write(photos.join(".oculto"), "x").unwrap();
        let (piezas, skipped) = locales(vec![photos, t.path().join("no-existe")]);
        assert_eq!((piezas.len(), skipped), (1, 1));
        assert_eq!(piezas[0].rel, "Fotos - 2024 - a.jpg");
        assert_eq!(piezas[0].size, 2);
    }

    #[cfg(unix)]
    #[test]
    fn lo_bajado_no_sale_de_la_carpeta_elegida() {
        let (root, out) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::os::unix::fs::symlink(out.path(), root.path().join("enlace")).unwrap();
        assert!(local_dir(root.path(), "enlace/x").is_err());
        let (dir, name) = local_dir(root.path(), "../.ssh/.bashrc").unwrap();
        assert!(dir.starts_with(root.path()) && !name.starts_with('.'));
        assert_eq!(
            dir.components().count(),
            root.path().components().count() + 2
        );
    }
}
