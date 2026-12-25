//! El explorador de archivos de la app: entra en el hub con su contraseña, como la web, y navega y
//! descarga por las mismas rutas. La cookie vive solo en memoria y nunca llega a la ventana.

use crate::commands::local_addr;
use crate::llavero;
use rede_agent::web::{self, Target};
use rede_core::config;
use rede_core::device::{self, Key};
use rede_core::incoming::{clean_name, mark_downloaded, place};
use rede_core::protocol::{self, DeviceView};
use rede_core::protocol::{FileEntry, Shares};
use rede_core::service::{self, Role};
use rede_core::tr;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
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
/// Cada cuántos bytes se avisa a la ventana de cómo va una descarga.
const STEP: u64 = 512 * 1024;

#[derive(Default)]
pub struct Sesion {
    entrada: Mutex<Option<Entrada>>,
    ultima: Mutex<Option<PathBuf>>,
    /// La descarga de varios que está en marcha, para poder pararla.
    lote: Mutex<Option<tokio::task::AbortHandle>>,
    /// Lo último que se ha soltado sobre la ventana. Las rutas las da el sistema, nunca la ventana web.
    soltado: Mutex<Vec<PathBuf>>,
}

/// Cuántos elementos se aceptan en un solo arrastre.
const DROP_MAX: usize = 1000;

impl Sesion {
    fn retener(&self, paths: Vec<PathBuf>) {
        if let Ok(mut slot) = self.soltado.lock() {
            *slot = paths;
        }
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
pub fn arrastre(app: &AppHandle, event: &tauri::DragDropEvent) {
    use tauri::{Emitter, Manager};
    let scale = app
        .get_webview_window("main")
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
    let _ = app.emit("arrastre", Arrastre { fase, x, y, n });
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
}

/// `None`: no hay sesión y hay que pedir la contraseña.
#[tauri::command]
pub async fn equipos_hub(sesion: State<'_, Sesion>) -> Answer<Option<Vec<EquipoVista>>> {
    let Some(entrada) = sesion.current() else {
        return Ok(None);
    };
    // Si el equipo cambió de hub, la sesión del anterior no sirve.
    let now = destino().map_err(|e| e.to_string())?;
    if now.is_none_or(|t| t.pin != entrada.target.pin) {
        sesion.set(None);
        return Ok(None);
    }
    let devices: Vec<DeviceView> = match web::get_json(
        &entrada.target,
        &entrada.cookie,
        protocol::DEVICES_PATH,
        MAX_JSON,
    )
    .await
    {
        Ok(d) => d,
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
            .map(|d| (d.name.clone(), d.hash.clone()))
            .collect();
    }
    Ok(Some(
        devices
            .into_iter()
            .map(|d| EquipoVista {
                nombre: d.name,
                conectado: d.online,
                visto: d.last_seen,
                recibe: d.inbox,
                carpetas: d.shares,
            })
            .collect(),
    ))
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

/// Para comparar al buscar: sin mayúsculas ni tildes, y da igual cómo estén escritas (macOS las
/// guarda descompuestas, NFD).
// shortcut: solo letras latinas; las demás escrituras se comparan tal cual.
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .map(|c| match c {
            'á' | 'à' | 'ä' | 'â' | 'ã' | 'å' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            c => c,
        })
        .collect()
}

#[derive(Serialize, Debug, PartialEq, Default)]
pub struct Aciertos {
    /// (equipo, carpeta, ruta, tamaño, fecha)
    lista: Vec<(String, String, String, u64, i64)>,
    total: usize,
}

/// Añade a `found` los archivos de un equipo cuya ruta contiene `needle` (ya plegada).
fn matches(found: &mut Aciertos, equipo: &str, shares: &Shares, needle: &str) {
    for (carpeta, files) in shares {
        for f in files.iter().filter(|f| fold(&f.path).contains(needle)) {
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
    let needle = fold(texto.trim());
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
/// Pregunta dónde guardar y descarga. `None`: se canceló.
#[tauri::command]
pub async fn descargar(
    app: AppHandle,
    sesion: State<'_, Sesion>,
    equipo: String,
    carpeta: String,
    ruta: String,
    progreso: Channel<u64>,
) -> Answer<Option<String>> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    let name = clean_name(ruta.rsplit('/').next().unwrap_or_default());
    let picked = tauri::async_runtime::spawn_blocking(move || {
        app.dialog().file().set_file_name(name).blocking_save_file()
    })
    .await
    .map_err(|e| e.to_string())?;
    let Some(to) = picked else {
        return Ok(None);
    };
    let to = to.into_path().map_err(|e| e.to_string())?;
    let url = download_path(&equipo, &carpeta, &ruta);
    let mut told = 0;
    web::download(&entrada.target, &entrada.cookie, &url, &to, |total| {
        // Puede volver atrás si hay que empezar de cero.
        if total.abs_diff(told) >= STEP {
            told = total;
            let _ = progreso.send(total);
        }
    })
    .await
    .map_err(|e| sesion.failed(e))?;
    mark_downloaded(&to);
    let shown = config::display_path(&to);
    if let Ok(mut last) = sesion.ultima.lock() {
        *last = Some(to);
    }
    Ok(Some(shown))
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

#[derive(Serialize, Clone)]
pub struct Lote {
    n: usize,
    total: usize,
    nombre: String,
}

#[derive(Serialize, Default)]
pub struct Resumen {
    hechos: usize,
    saltados: usize,
    fallidos: usize,
    /// El primer fallo.
    error: String,
    carpeta: String,
}

/// Baja un archivo a su sitio sin pisar nada. `false`: ya estaba.
async fn fetch_into(
    entrada: &Entrada,
    url: &str,
    root: &Path,
    rel: &str,
    size: u64,
) -> io::Result<bool> {
    let (dir, name) = local_dir(root, rel)?;
    // shortcut: mismo nombre y tamaño se da por el mismo archivo; comparar contenidos pediría que
    // el agente diera huellas.
    if std::fs::symlink_metadata(dir.join(&name)).is_ok_and(|m| m.is_file() && m.len() == size) {
        return Ok(false);
    }
    // Se baja a un nombre propio y fijo (así se reanuda) y se coloca sin pisar.
    let short: String = name.chars().take(40).collect();
    // Con la dirección entera resumida: dos archivos parecidos no comparten temporal.
    let mut hasher = DefaultHasher::new();
    url.hash(&mut hasher);
    let staging = dir.join(format!(".{short}-{:x}.rede", hasher.finish()));
    web::download(&entrada.target, &entrada.cookie, url, &staging, |_| {}).await?;
    mark_downloaded(&staging);
    place(&staging, &dir, &name)?;
    Ok(true)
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
    progreso: Channel<Lote>,
) -> Answer<Option<Resumen>> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    let shares = shares_of(&sesion, &equipo).await?;
    let files = shares.get(&carpeta).map_or(&[][..], Vec::as_slice);
    let chosen: Vec<(String, String, u64)> = seleccion(files, &base, &carpetas, &archivos, todo)
        .into_iter()
        .map(|(path, rel, size)| {
            let url = download_path(&equipo, &carpeta, path);
            (url, rel.to_owned(), size)
        })
        .collect();
    if chosen.len() > BATCH_MAX {
        return Err(tr!(
            "more than {BATCH_MAX} files: choose fewer",
            "más de {BATCH_MAX} archivos: elige menos"
        ));
    }
    let picked =
        tauri::async_runtime::spawn_blocking(move || app.dialog().file().blocking_pick_folder())
            .await
            .map_err(|e| e.to_string())?;
    let Some(to) = picked else {
        return Ok(None);
    };
    let root = to.into_path().map_err(|e| e.to_string())?;
    let done = Arc::new(Mutex::new(Resumen {
        carpeta: config::display_path(&root),
        ..Resumen::default()
    }));
    let tally = done.clone();
    let task = tauri::async_runtime::spawn(async move {
        let total = chosen.len();
        for (n, (url, rel, size)) in chosen.into_iter().enumerate() {
            let _ = progreso.send(Lote {
                n: n + 1,
                total,
                nombre: rel.clone(),
            });
            let result = fetch_into(&entrada, &url, &root, &rel, size).await;
            let Ok(mut tally) = tally.lock() else {
                return;
            };
            match result {
                Ok(true) => tally.hechos += 1,
                Ok(false) => tally.saltados += 1,
                Err(e) => {
                    tally.fallidos += 1;
                    if tally.error.is_empty() {
                        tally.error = format!("{rel}: {e}");
                    }
                    // Sin sesión fallarían todos.
                    if e.kind() == ErrorKind::PermissionDenied {
                        return;
                    }
                }
            }
        }
    });
    if let Ok(mut slot) = sesion.lote.lock() {
        *slot = Some(task.inner().abort_handle());
    }
    // Parada a medias, lo ya bajado se queda y la que iba a medias se reanudará.
    let _ = task.await;
    let summary = done.lock().map(|mut r| std::mem::take(&mut *r));
    Ok(summary.ok())
}

#[tauri::command]
pub async fn cancelar_descarga(sesion: State<'_, Sesion>) -> Answer<()> {
    if let Some(task) = sesion.lote.lock().ok().and_then(|mut l| l.take()) {
        task.abort();
    }
    Ok(())
}

/// Cuánto va del envío: qué archivo, y bytes hechos y totales.
#[derive(Serialize, Clone)]
pub struct Envio {
    nombre: String,
    hecho: u64,
    total: u64,
}

/// Manda cada archivo de `files` (las carpetas se saltan) a `equipo`. Devuelve (enviados, saltados).
async fn send_paths(
    sesion: &Sesion,
    equipo: &str,
    files: Vec<PathBuf>,
    progreso: Channel<Envio>,
) -> Answer<(usize, usize)> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    let (mut sent, mut skipped) = (0, 0);
    for from in files {
        if !std::fs::metadata(&from).is_ok_and(|m| m.is_file()) {
            skipped += 1;
            continue;
        }
        let nombre = from
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let total = std::fs::metadata(&from).map_or(0, |m| m.len());
        let (tell, name, mut told) = (progreso.clone(), nombre.clone(), 0);
        let report = move |hecho| {
            if hecho == 0 || hecho - told >= STEP {
                told = hecho;
                let _ = tell.send(Envio {
                    nombre: name.clone(),
                    hecho,
                    total,
                });
            }
        };
        web::send_file(&entrada.target, &entrada.cookie, equipo, &from, report)
            .await
            .map_err(|e| format!("{nombre}: {}", sesion.failed(e)))?;
        sent += 1;
    }
    Ok((sent, skipped))
}

/// Pregunta qué archivos y los manda a `equipo`. Devuelve cuántos han llegado.
#[tauri::command]
pub async fn enviar(
    app: AppHandle,
    sesion: State<'_, Sesion>,
    equipo: String,
    progreso: Channel<Envio>,
) -> Answer<(usize, usize)> {
    sesion.current().ok_or_else(not_signed_in)?;
    let picked =
        tauri::async_runtime::spawn_blocking(move || app.dialog().file().blocking_pick_files())
            .await
            .map_err(|e| e.to_string())?;
    let files = picked
        .unwrap_or_default()
        .into_iter()
        .filter_map(|f| f.into_path().ok())
        .collect();
    send_paths(&sesion, &equipo, files, progreso).await
}

/// Manda lo que se acaba de soltar sobre la ventana.
#[tauri::command]
pub async fn enviar_soltado(
    sesion: State<'_, Sesion>,
    equipo: String,
    progreso: Channel<Envio>,
) -> Answer<(usize, usize)> {
    let files = sesion.soltado();
    send_paths(&sesion, &equipo, files, progreso).await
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
pub async fn mostrar_descarga(sesion: State<'_, Sesion>) -> Answer<()> {
    let last = sesion.ultima.lock().ok().and_then(|l| l.clone());
    match last.as_deref().and_then(std::path::Path::parent) {
        Some(dir) => abrir(dir.as_os_str()).map_err(|e| e.to_string()),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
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
            assert_eq!(fold(text), "cancion");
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
