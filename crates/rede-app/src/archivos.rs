//! El explorador de archivos de la app: entra en el hub con su contraseña, como la web, y navega y
//! descarga por las mismas rutas. La cookie vive solo en memoria y nunca llega a la ventana.

use crate::commands::local_addr;
use rede_agent::web::{self, Target};
use rede_core::config;
use rede_core::device::{self, Key};
use rede_core::incoming::clean_name;
use rede_core::protocol::{self, DeviceView};
use rede_core::protocol::{FileEntry, Shares};
use rede_core::service::{self, Role};
use rede_core::tr;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::ipc::Channel;
use tauri::{AppHandle, State};
use tauri_plugin_dialog::DialogExt;

type Answer<T> = Result<T, String>;

/// Tope de la lista de equipos o de archivos de uno: son solo nombres y tamaños.
const MAX_JSON: usize = 64 << 20;
/// Lo que se dibuja de una carpeta; el resto se cuenta.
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
}

#[derive(Clone)]
struct Entrada {
    target: Target,
    cookie: String,
    cache: HashMap<String, (Instant, Arc<Shares>)>,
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
    fn current(&self) -> Option<Entrada> {
        self.entrada.lock().ok()?.clone()
    }

    fn set(&self, entrada: Option<Entrada>) {
        if let Ok(mut slot) = self.entrada.lock() {
            *slot = entrada;
        }
    }

    /// Una sesión caducada se olvida, para que la ventana vuelva a pedir la contraseña.
    fn failed(&self, e: io::Error) -> String {
        if e.kind() == ErrorKind::PermissionDenied {
            self.set(None);
        }
        e.to_string()
    }
}

#[tauri::command]
pub async fn entrar(sesion: State<'_, Sesion>, clave: String) -> Answer<()> {
    let target = destino().map_err(|e| e.to_string())?.ok_or_else(|| {
        tr!(
            "pair this device with a hub first",
            "primero empareja este equipo con un hub"
        )
    })?;
    let cookie = web::login(&target, &clave)
        .await
        .map_err(|e| e.to_string())?;
    sesion.set(Some(Entrada {
        target,
        cookie,
        cache: HashMap::new(),
    }));
    Ok(())
}

#[tauri::command]
pub async fn salir(sesion: State<'_, Sesion>) -> Answer<()> {
    if let Some(entrada) = sesion.current() {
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
    let cached = entrada
        .cache
        .get(equipo)
        .filter(|(at, _)| at.elapsed() < FRESH);
    if let Some((_, shares)) = cached {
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
            .insert(equipo.to_owned(), (Instant::now(), shares.clone()));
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
    let mut url = format!(
        "{}/{}/{}",
        protocol::DOWNLOAD_PATH,
        web::encode(&equipo),
        web::encode(&carpeta)
    );
    for part in ruta.split('/') {
        url.push('/');
        url.push_str(&web::encode(part));
    }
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
    let shown = config::display_path(&to);
    if let Ok(mut last) = sesion.ultima.lock() {
        *last = Some(to);
    }
    Ok(Some(shown))
}

/// Cuánto va del envío: qué archivo, y bytes hechos y totales.
#[derive(Serialize, Clone)]
pub struct Envio {
    nombre: String,
    hecho: u64,
    total: u64,
}

/// Pregunta qué archivos y los manda a `equipo`. Devuelve cuántos han llegado.
#[tauri::command]
pub async fn enviar(
    app: AppHandle,
    sesion: State<'_, Sesion>,
    equipo: String,
    progreso: Channel<Envio>,
) -> Answer<usize> {
    let entrada = sesion.current().ok_or_else(not_signed_in)?;
    let picked =
        tauri::async_runtime::spawn_blocking(move || app.dialog().file().blocking_pick_files())
            .await
            .map_err(|e| e.to_string())?;
    let files = picked.unwrap_or_default();
    let count = files.len();
    for file in files {
        let from = file.into_path().map_err(|e| e.to_string())?;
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
        web::send_file(&entrada.target, &entrada.cookie, &equipo, &from, report)
            .await
            .map_err(|e| format!("{nombre}: {}", sesion.failed(e)))?;
    }
    Ok(count)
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
}
