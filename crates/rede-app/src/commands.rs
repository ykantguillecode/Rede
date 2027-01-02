//! Lo que la web puede pedir. Todo corre fuera del hilo de la ventana (buscar tarda, Argon2 tarda,
//! y el selector de carpetas se atasca si se llama desde él en macOS).

use rede_core::config::{self, Config};
use rede_core::desktop::{self, Desktop};
use rede_core::device::{self, Key};
use rede_core::discover::{self, Kind};
use rede_core::i18n::{self, Settings};
use rede_core::service::{self, HubArgs, PORT, Role};
use rede_core::tr;
use serde::Serialize;
use std::io::{self, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tauri::AppHandle;
use tauri_plugin_dialog::DialogExt;

type Answer<T> = Result<T, String>;

pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Answer<T> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[derive(Serialize)]
pub struct RoleState {
    instalado: bool,
    /// `None`: no se puede saber (Windows).
    en_marcha: Option<bool>,
}

fn role(name: service::Role) -> RoleState {
    let instalado = service::installed(name);
    RoleState {
        instalado,
        en_marcha: if instalado {
            service::running(name)
        } else {
            Some(false)
        },
    }
}

#[derive(Serialize)]
pub struct State {
    idioma: String,
    trozos: bool,
    tema: String,
    windows: bool,
    mac: bool,
    /// Primera vez: todavía no se ha dicho qué hace este equipo.
    primera_vez: bool,
    /// Dirección del hub con el que está emparejado. Del `agent.json` no sale nada más.
    hub_emparejado: Option<String>,
    agente: RoleState,
    hub: RoleState,
    /// El hub instalado está abierto a la red de casa.
    red: bool,
    mensaje_agente: String,
    carpetas: Vec<(String, String)>,
    /// Dónde caen los archivos que mandan otros equipos; `None`: no se reciben.
    bandeja: Option<String>,
    /// Se indexa el contenido de lo compartido, para poder buscar en él.
    indice: bool,
    maletines: Vec<crate::maletines::Maletin>,
    direcciones: Vec<String>,
    equipos: Vec<String>,
}

fn inbox() -> io::Result<Option<PathBuf>> {
    let (home, user) = (config::rede_home()?, config::user_home()?);
    let _lock = config::lock(&home)?;
    Ok(Config::load(&home, &user)?.inbox)
}

fn indexing() -> io::Result<bool> {
    let (home, user) = (config::rede_home()?, config::user_home()?);
    let _lock = config::lock(&home)?;
    Ok(Config::load(&home, &user)?.index)
}

fn shares() -> io::Result<Vec<(String, String)>> {
    let (home, user) = (config::rede_home()?, config::user_home()?);
    let _lock = config::lock(&home)?;
    Ok(Config::load(&home, &user)?
        .shares
        .iter()
        .map(|(name, dir)| (name.clone(), config::display_path(dir)))
        .collect())
}

/// Cómo se llega al hub desde este mismo equipo: depende de dónde escuche.
fn local_host() -> String {
    match service::installed_hub().map(|h| h.bind) {
        Some(ip) if !ip.is_loopback() && !ip.is_unspecified() => ip.to_string(),
        _ => "localhost".into(),
    }
}

fn url(host: &str) -> String {
    match host.parse::<IpAddr>() {
        Ok(ip) => format!("https://{}", SocketAddr::new(ip, hub_port())),
        Err(_) => format!("https://{host}:{}", hub_port()),
    }
}

/// `ip:puerto` para que este mismo equipo se conecte a su hub.
pub(crate) fn local_addr() -> String {
    // Con nombre no vale: el hub puede no estar escuchando en la IPv6 de `localhost`.
    let host = match local_host().as_str() {
        "localhost" => "127.0.0.1".to_owned(),
        other => other.to_owned(),
    };
    url(&host).trim_start_matches("https://").to_owned()
}

/// Las direcciones en las que la web responde de verdad.
fn addresses() -> Vec<String> {
    let mut hosts = vec![local_host()];
    if service::installed_hub()
        .map(|h| h.bind)
        .is_some_and(|ip| ip.is_unspecified())
    {
        hosts.extend(config::local_ipv4s().iter().map(ToString::to_string));
    }
    hosts.iter().map(|h| url(h)).collect()
}

#[tauri::command]
pub async fn estado() -> Answer<State> {
    blocking(|| {
        let home = config::rede_home()?;
        // Puede haberlo cambiado `rede language`.
        i18n::reload(&home);
        let settings = i18n::load(&home);
        let hub_emparejado = Key::load(&home).ok().map(|k| k.hub);
        Ok(State {
            idioma: settings.lang,
            trozos: settings.parts,
            tema: settings.theme,
            windows: cfg!(windows),
            mac: cfg!(target_os = "macos"),
            primera_vez: hub_emparejado.is_none()
                && service::chosen(Role::Agent).is_none()
                && service::chosen(Role::Hub).is_none(),
            hub_emparejado,
            agente: role(Role::Agent),
            hub: role(Role::Hub),
            red: service::installed_hub()
                .map(|h| h.bind)
                .is_some_and(|ip| !ip.is_loopback()),
            mensaje_agente: std::fs::read_to_string(device::status_file(&home)).unwrap_or_default(),
            carpetas: shares()?,
            bandeja: inbox()?.map(|dir| config::display_path(&dir)),
            indice: indexing()?,
            maletines: crate::maletines::lista()?,
            direcciones: addresses(),
            equipos: rede_hub::auth::paired(&home)
                .unwrap_or_default()
                .into_iter()
                .map(|(name, _)| name)
                .collect(),
        })
    })
    .await
}

#[tauri::command]
pub async fn ajustes(
    app: AppHandle,
    idioma: String,
    tema: String,
    trozos: Option<bool>,
) -> Answer<()> {
    blocking(move || {
        let home = config::rede_home()?;
        let settings = Settings {
            lang: idioma,
            theme: tema,
            parts: trozos.unwrap_or_else(|| i18n::load(&home).parts),
        };
        i18n::save(&home, &settings)
    })
    .await?;
    crate::retranslate_tray(&app).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn buscar() -> Answer<Vec<(String, String)>> {
    blocking(|| {
        Ok(discover::browse(Kind::Hub, Duration::from_secs(3))?
            .into_iter()
            .map(|f| (f.name, f.addr.to_string()))
            .collect())
    })
    .await
}

fn filled(text: String) -> Option<String> {
    Some(text.trim().to_owned()).filter(|t| !t.is_empty())
}

/// Tras emparejar, el agente se enciende solo (y si ya lo estaba, se reinicia con el pase nuevo).
/// Si falla, el emparejamiento ya está hecho: se avisa sin darlo por fallido.
fn start_agent(name: String) -> String {
    let done = if service::installed(Role::Agent) {
        start(Role::Agent, false)
    } else {
        auto(Role::Agent)
    };
    match done {
        Ok(()) if !service::installed(Role::Agent) => {
            tr!(
                "{name} (the agent is off: press “Turn on”)",
                "{name} (el agente está apagado: pulsa «Encender»)"
            )
        }
        Ok(()) => name,
        Err(e) => tr!(
            "{name} (but the agent could not be started: {e})",
            "{name} (pero no he podido encender el agente: {e})"
        ),
    }
}

/// La IP concreta que alguien puso con `--bind` se recuerda aunque se apague el hub.
const BIND_FILE: &str = "hub-bind";

fn network_bind() -> String {
    let specific = |ip: &IpAddr| !ip.is_loopback();
    service::installed_hub()
        .map(|h| h.bind)
        .filter(specific)
        .or_else(|| {
            let saved = std::fs::read_to_string(config::rede_home().ok()?.join(BIND_FILE)).ok()?;
            saved.trim().parse().ok().filter(specific)
        })
        .map_or_else(|| "0.0.0.0".into(), |ip| ip.to_string())
}

/// El puerto del hub de este equipo.
fn hub_port() -> u16 {
    service::installed_hub().map_or(PORT, |h| h.port)
}

fn arguments(role: Role, network: bool) -> Vec<String> {
    match role {
        Role::Agent => service::agent_args(),
        // Lo que alguien puso al instalar el hub (puerto, nombres...) no se pierde.
        Role::Hub => {
            let mut hub = service::installed_hub().unwrap_or_default();
            hub.bind = if network {
                network_bind().parse().unwrap_or(hub.bind)
            } else {
                HubArgs::default().bind
            };
            hub.to_args()
        }
    }
}

fn current() -> io::Result<PathBuf> {
    std::env::current_exe()?.canonicalize()
}

/// Arranque automático sin que nadie lo pida (ver `service::auto_install`).
fn auto(role: Role) -> io::Result<()> {
    service::auto_install(role, &current()?, &arguments(role, false), true).map(drop)
}

/// En cada arranque de la app: si ya está emparejado y nunca se ha apagado, el agente queda puesto.
pub fn first_run() {
    let paired = config::rede_home().is_ok_and(|h| device::paired(&h));
    if paired && let Err(e) = auto(Role::Agent) {
        eprintln!(
            "{}",
            tr!("warning: autostart: {e}", "aviso: arranque automático: {e}")
        );
    }
}

/// La pregunta de la primera vez: qué hace este equipo. El hub pide ya su contraseña y queda
/// visible en la red de casa; sin contraseña no se abre.
#[tauri::command]
pub async fn elegir(hub: bool, agente: bool, clave: Option<String>) -> Answer<()> {
    blocking(move || {
        if hub && let Some(password) = clave.filter(|c| !c.is_empty()) {
            rede_hub::auth::set_password(&config::rede_home()?, &password)?;
        }
        service::remember(Role::Agent, agente)?;
        service::remember(Role::Hub, hub)?;
        // El agente se enciende al emparejar.
        if hub && !service::installed(Role::Hub) {
            let protected = rede_hub::auth::has_password(&config::rede_home()?);
            start(Role::Hub, protected)?;
        }
        // Las dos cosas: se empareja consigo mismo y el agente queda encendido.
        if hub && agente {
            start_agent(pair_here()?);
        }
        Ok(())
    })
    .await
}

#[tauri::command]
pub async fn emparejar(
    direccion: String,
    codigo: String,
    clave: String,
    nombre: String,
) -> Answer<String> {
    blocking(move || {
        let home = config::rede_home()?;
        let (code, name) = (codigo.trim().to_owned(), filled(nombre));
        // Mientras dura, este equipo se deja ver en `rede discover`.
        let advert = name
            .clone()
            .map_or_else(config::hostname, Ok)
            .and_then(|n| discover::advertise(Kind::Agent, &n, 9, [0, 0, 0, 0].into()));
        let result = match filled(direccion) {
            None => {
                let hubs = discover::browse(Kind::Hub, Duration::from_secs(3))?;
                tauri::async_runtime::block_on(rede_agent::pair_found(
                    &home, &hubs, name, &code, &clave,
                ))
            }
            Some(mut addr) => {
                if !addr.contains(':') {
                    addr = format!("{addr}:{PORT}");
                }
                tauri::async_runtime::block_on(rede_agent::pair(&home, &addr, name, &code, &clave))
            }
        };
        if let Ok(daemon) = advert {
            let _ = daemon.shutdown();
        }
        Ok(start_agent(result?))
    })
    .await
}

/// Hub y agente en el mismo equipo: la huella se lee del disco, así que no hay nada que teclear.
/// Reintenta unos segundos porque el hub puede estar acabando de arrancar.
fn pair_here() -> io::Result<String> {
    let home = config::rede_home()?;
    let addr = local_addr();
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let attempt = rede_hub::tls::pin(&home).and_then(|pin| {
            let pin = rede_core::auth::hex(&pin);
            let code = rede_hub::auth::issue_code(&home)?;
            tauri::async_runtime::block_on(rede_agent::join(&home, &addr, None, &code, |seen| {
                seen == pin
            }))
        });
        match attempt {
            // Un "no" del hub no cambia por insistir.
            Err(e) if e.kind() != ErrorKind::PermissionDenied && Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(200));
            }
            done => return done,
        }
    }
}

#[tauri::command]
pub async fn emparejar_aqui() -> Answer<String> {
    blocking(|| Ok(start_agent(pair_here()?))).await
}

/// Empieza a compartir varias carpetas; una que falle no impide las demás. Devuelve el aviso.
fn share_dirs(dirs: Vec<PathBuf>) -> io::Result<String> {
    let (home, user) = (config::rede_home()?, config::user_home()?);
    let results = {
        let _lock = config::lock(&home)?;
        let mut cfg = Config::load(&home, &user)?;
        let results = cfg.add_shares(&home, &user, &dirs);
        cfg.save(&home)?;
        results
    };
    let added = results.iter().filter(|(_, r)| r.is_ok()).count();
    let failed: Vec<String> = results
        .iter()
        .filter_map(|(dir, r)| r.as_ref().err().map(|e| format!("{}: {e}", dir.display())))
        .collect();
    if added == 0 && !failed.is_empty() {
        return Err(io::Error::other(failed.join("\n")));
    }
    // En el equipo del hub, compartir una carpeta basta para verla: se empareja consigo mismo.
    if added > 0 && service::installed(Role::Hub) && !device::paired(&home) {
        service::remember(Role::Agent, true)?;
        start_agent(pair_here()?);
    }
    let mut note = match added {
        0 => String::new(),
        n => tr!(
            "Now sharing {n} folder(s).",
            "Ahora se comparten {n} carpeta(s)."
        ),
    };
    if !failed.is_empty() {
        let list = failed.join("; ");
        note += &tr!(" Could not add: {list}", " No se han podido añadir: {list}");
    }
    Ok(note)
}

/// Elige una o varias carpetas y las empieza a compartir.
#[tauri::command]
pub async fn anadir_carpeta(app: AppHandle) -> Answer<String> {
    blocking(move || {
        let Some(picked) = app.dialog().file().blocking_pick_folders() else {
            return Ok(String::new());
        };
        let dirs = picked
            .into_iter()
            .map(|p| p.into_path().map_err(io::Error::other))
            .collect::<io::Result<Vec<_>>>()?;
        share_dirs(dirs)
    })
    .await
}

/// Comparte las carpetas que se acaban de soltar sobre la ventana (los archivos sueltos se ignoran).
#[tauri::command]
pub async fn anadir_soltado(sesion: tauri::State<'_, crate::archivos::Sesion>) -> Answer<String> {
    let dirs: Vec<PathBuf> = sesion
        .soltado()
        .into_iter()
        .filter(|p| p.is_dir())
        .collect();
    if dirs.is_empty() {
        return Err(tr!(
            "Drop folders here; single files can be sent to another device instead",
            "Suelta aquí carpetas; los archivos sueltos se pueden enviar a otro equipo"
        ));
    }
    blocking(move || share_dirs(dirs)).await
}

/// Confirmado en la ventana: comparte las `n` primeras carpetas pedidas desde un menú.
#[tauri::command]
pub async fn pedido_compartir(
    sesion: tauri::State<'_, crate::archivos::Sesion>,
    n: usize,
) -> Answer<String> {
    let dirs = sesion.confirmado(true, n);
    blocking(move || share_dirs(dirs)).await
}

#[derive(Serialize)]
pub struct Integracion {
    id: &'static str,
    nombre: String,
    instalada: bool,
}

#[derive(Serialize)]
pub struct Integraciones {
    lista: Vec<Integracion>,
    nota: Option<String>,
}

#[tauri::command]
pub async fn integraciones() -> Answer<Integraciones> {
    blocking(|| {
        let home = config::user_home()?;
        let exe = std::env::current_exe()?;
        Ok(Integraciones {
            lista: Desktop::here()
                .iter()
                .map(|&d| Integracion {
                    id: d.id(),
                    nombre: d.name(),
                    instalada: desktop::installed(d, &home),
                })
                .collect(),
            nota: cfg!(target_os = "linux").then(|| desktop::thunar(&exe)),
        })
    })
    .await
}

#[tauri::command]
pub async fn integrar(id: String, poner: bool) -> Answer<()> {
    blocking(move || {
        let home = config::user_home()?;
        let which = Desktop::from_id(&id).ok_or(io::ErrorKind::InvalidInput)?;
        if poner {
            desktop::install(which, &home, &std::env::current_exe()?)
        } else {
            desktop::uninstall(which, &home)
        }
    })
    .await
}

/// Enciende (eligiendo la carpeta) o apaga la recepción de archivos.
#[tauri::command]
pub async fn bandeja(app: AppHandle, encender: bool) -> Answer<()> {
    blocking(move || {
        let dir = if encender {
            let Some(picked) = app.dialog().file().blocking_pick_folder() else {
                return Ok(());
            };
            Some(picked.into_path().map_err(io::Error::other)?)
        } else {
            None
        };
        let (home, user) = (config::rede_home()?, config::user_home()?);
        let _lock = config::lock(&home)?;
        let mut cfg = Config::load(&home, &user)?;
        let old = cfg.set_inbox(&home, &user, dir.as_deref())?;
        cfg.save(&home)?;
        if let Some(old) = old {
            rede_core::incoming::forget_transfers(&old);
        }
        Ok(())
    })
    .await
}

/// Enciende o apaga la búsqueda en el contenido de lo que comparte este equipo.
#[tauri::command]
pub async fn indexar(encender: bool) -> Answer<()> {
    blocking(move || {
        let (home, user) = (config::rede_home()?, config::user_home()?);
        let _lock = config::lock(&home)?;
        Config::load(&home, &user)?.set_index(&home, encender)
    })
    .await
}

#[tauri::command]
pub async fn abrir_bandeja() -> Answer<()> {
    blocking(|| match inbox()? {
        Some(dir) => crate::archivos::abrir(dir.as_os_str()),
        None => Ok(()),
    })
    .await
}

/// Abre la web del hub en el navegador. La dirección la decide Rust, nunca la ventana.
#[tauri::command]
pub async fn abrir_archivos() -> Answer<()> {
    blocking(|| {
        let addr = crate::archivos::destino()?
            .map_or_else(|| url(&local_host()), |t| format!("https://{}", t.addr));
        crate::archivos::abrir(addr.as_ref())
    })
    .await
}

#[tauri::command]
pub async fn quitar_carpeta(nombre: String) -> Answer<()> {
    blocking(move || {
        let (home, user) = (config::rede_home()?, config::user_home()?);
        let _lock = config::lock(&home)?;
        let mut cfg = Config::load(&home, &user)?;
        cfg.remove_share(&nombre)?;
        cfg.save(&home)
    })
    .await
}

/// Antes de reinstalar o quitar el hub: la IP concreta de `--bind` no se pierde.
fn remember_bind() -> io::Result<()> {
    let bind = network_bind();
    if bind != "0.0.0.0" {
        let home = config::rede_home()?;
        config::write_atomic(&home.join(BIND_FILE), bind.as_bytes())?;
    }
    Ok(())
}

fn start(role: Role, network: bool) -> io::Result<()> {
    if role == Role::Hub {
        remember_bind()?;
    }
    service::install(role, &current()?, &arguments(role, network), false, true)
}

/// Hub escuchando en la red y con `name` en el certificado (para entrar por Tailscale). Reinicia el hub.
pub(crate) fn expose_hub(name: Option<&str>) -> io::Result<()> {
    let mut hub = service::installed_hub().unwrap_or_default();
    hub.bind = network_bind().parse().unwrap_or(hub.bind);
    if let Some(name) = name
        && !hub.names.iter().any(|n| n.eq_ignore_ascii_case(name))
    {
        hub.names.push(name.to_owned());
    }
    remember_bind()?;
    service::install(Role::Hub, &current()?, &hub.to_args(), false, true)
}

#[tauri::command]
pub async fn activar(rol: String, encender: bool, red: bool) -> Answer<()> {
    blocking(move || {
        let role = match rol.as_str() {
            "agent" => Role::Agent,
            "hub" => Role::Hub,
            _ => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    tr!("unknown role", "rol desconocido"),
                ));
            }
        };
        if encender {
            if role == Role::Hub && red && !rede_hub::auth::has_password(&config::rede_home()?) {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    tr!(
                        "set a web password before opening it to the network",
                        "antes de abrirlo a la red, ponle una contraseña a la web"
                    ),
                ));
            }
            start(role, red)
        } else {
            if role == Role::Hub {
                remember_bind()?;
            }
            service::uninstall(role)
        }
    })
    .await
}

#[tauri::command]
pub async fn contrasena(texto: String) -> Answer<()> {
    blocking(move || rede_hub::auth::set_password(&config::rede_home()?, &texto)).await
}

/// El código para que un equipo se una; con la contraseña del hub es todo lo que hace falta.
#[tauri::command]
pub async fn invitar() -> Answer<String> {
    blocking(|| {
        let home = config::rede_home()?;
        let fail = |msg: String| Err(io::Error::new(ErrorKind::NotFound, msg));
        if rede_hub::tls::pin(&home).is_err() {
            return fail(tr!(
                "turn on the hub on this device first",
                "primero enciende el hub en este equipo"
            ));
        }
        if !rede_hub::auth::has_password(&home) {
            return fail(tr!(
                "set the hub password first",
                "primero ponle contraseña al hub"
            ));
        }
        rede_hub::auth::issue_code(&home)
    })
    .await
}

#[tauri::command]
pub async fn olvidar(nombre: String) -> Answer<()> {
    blocking(move || rede_hub::auth::forget(&config::rede_home()?, &nombre)).await
}
