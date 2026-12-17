//! Lo que la web puede pedir. Todo corre fuera del hilo de la ventana (buscar tarda, Argon2 tarda,
//! y el selector de carpetas se atasca si se llama desde él en macOS).

use crate::PORT;
use rede_core::config::{self, Config};
use rede_core::discover::{self, Kind};
use rede_core::i18n::{self, Settings};
use rede_core::service;
use rede_core::tr;
use serde::Serialize;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tauri::AppHandle;
use tauri_plugin_dialog::DialogExt;

type Answer<T> = Result<T, String>;

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Answer<T> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[derive(Serialize)]
pub struct Role {
    instalado: bool,
    /// `None`: no se puede saber (Windows).
    en_marcha: Option<bool>,
}

fn role(name: &str) -> Role {
    let instalado = service::installed(name);
    Role {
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
    tema: String,
    windows: bool,
    /// Primera vez: todavía no se ha dicho qué hace este equipo.
    primera_vez: bool,
    /// Dirección del hub con el que está emparejado. Del `agent.json` no sale nada más.
    hub_emparejado: Option<String>,
    agente: Role,
    hub: Role,
    /// El hub instalado está abierto a la red de casa.
    red: bool,
    mensaje_agente: String,
    carpetas: Vec<(String, String)>,
    direcciones: Vec<String>,
    equipos: Vec<String>,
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

#[tauri::command]
pub async fn estado() -> Answer<State> {
    blocking(|| {
        let home = config::rede_home()?;
        // Puede haberlo cambiado `rede language`.
        i18n::reload();
        let settings = i18n::load(&home);
        let hub_emparejado = std::fs::read(home.join("agent.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["hub"].as_str().map(str::to_owned));
        Ok(State {
            idioma: settings.lang,
            tema: settings.theme,
            windows: cfg!(windows),
            primera_vez: hub_emparejado.is_none()
                && service::chosen("agent").is_none()
                && service::chosen("hub").is_none(),
            hub_emparejado,
            agente: role("agent"),
            hub: role("hub"),
            red: service::unit_text("hub").is_some_and(|t| t.contains("0.0.0.0")),
            mensaje_agente: std::fs::read_to_string(home.join("agent-status.txt"))
                .unwrap_or_default(),
            carpetas: shares()?,
            direcciones: std::iter::once("localhost".to_owned())
                .chain(config::local_ipv4s().iter().map(ToString::to_string))
                .map(|host| format!("https://{host}:{PORT}"))
                .collect(),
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
pub async fn ajustes(app: AppHandle, idioma: String, tema: String) -> Answer<()> {
    blocking(|| {
        let settings = Settings {
            lang: idioma,
            theme: tema,
        };
        i18n::save(&config::rede_home()?, &settings)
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
    let done = if service::installed("agent") {
        start("agent", false)
    } else {
        auto("agent")
    };
    match done {
        Ok(()) if !service::installed("agent") => {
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

fn arguments(name: &str, network: bool) -> Vec<String> {
    let mut args = vec![name.to_owned()];
    if name == "hub" {
        let bind = if network { "0.0.0.0" } else { "127.0.0.1" };
        args.extend(["--bind".into(), bind.into()]);
    } else if cfg!(windows) {
        args.push("--background".into());
    }
    args
}

fn current() -> io::Result<PathBuf> {
    std::env::current_exe()?.canonicalize()
}

/// Arranque automático sin que nadie lo pida (ver `service::auto_install`).
fn auto(name: &str) -> io::Result<()> {
    service::auto_install(name, &current()?, &arguments(name, false), true).map(drop)
}

/// En cada arranque de la app: si ya está emparejado y nunca se ha apagado, el agente queda puesto.
pub fn first_run() {
    let paired = config::rede_home().is_ok_and(|h| h.join("agent.json").exists());
    if paired && let Err(e) = auto("agent") {
        eprintln!(
            "{}",
            tr!("warning: autostart: {e}", "aviso: arranque automático: {e}")
        );
    }
}

/// La pregunta de la primera vez: qué hace este equipo.
#[tauri::command]
pub async fn elegir(hub: bool, agente: bool) -> Answer<()> {
    blocking(move || {
        service::remember("agent", agente)?;
        service::remember("hub", hub)?;
        // El agente se enciende al emparejar; el hub ya, y solo para este equipo hasta tener contraseña.
        if hub && !service::installed("hub") {
            start("hub", false)?;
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
    huella: String,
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
            // Sin dirección solo vale la huella entera: ver `join_found`.
            None => {
                let hubs = discover::browse(Kind::Hub, Duration::from_secs(3))?;
                tauri::async_runtime::block_on(rede_agent::join_found(
                    &home, &hubs, name, &code, &huella,
                ))
            }
            Some(mut addr) => {
                if !addr.contains(':') {
                    addr = format!("{addr}:{PORT}");
                }
                tauri::async_runtime::block_on(rede_agent::join(
                    &home,
                    &addr,
                    name,
                    &code,
                    |seen| rede_agent::pin_matches(&huella, seen, false),
                ))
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
    let addr = format!("127.0.0.1:{PORT}");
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

#[tauri::command]
pub async fn anadir_carpeta(app: AppHandle) -> Answer<()> {
    blocking(move || {
        let Some(picked) = app.dialog().file().blocking_pick_folder() else {
            return Ok(());
        };
        let dir: PathBuf = picked.into_path().map_err(io::Error::other)?;
        let (home, user) = (config::rede_home()?, config::user_home()?);
        let _lock = config::lock(&home)?;
        let mut cfg = Config::load(&home, &user)?;
        cfg.add_share(&home, &user, &dir, None)?;
        cfg.save(&home)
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

fn start(name: &str, network: bool) -> io::Result<()> {
    service::install(name, &current()?, &arguments(name, network), false, true)
}

#[tauri::command]
pub async fn activar(rol: String, encender: bool, red: bool) -> Answer<()> {
    blocking(move || {
        if rol != "agent" && rol != "hub" {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                tr!("unknown role", "rol desconocido"),
            ));
        }
        if encender {
            if rol == "hub" && red && !rede_hub::auth::has_password(&config::rede_home()?) {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    tr!(
                        "set a web password before opening it to the network",
                        "antes de abrirlo a la red, ponle una contraseña a la web"
                    ),
                ));
            }
            start(&rol, red)
        } else {
            service::uninstall(&rol)
        }
    })
    .await
}

#[tauri::command]
pub async fn contrasena(texto: String) -> Answer<()> {
    blocking(move || rede_hub::auth::set_password(&config::rede_home()?, &texto)).await
}

#[derive(Serialize)]
pub struct Invite {
    codigo: String,
    huella: String,
}

#[tauri::command]
pub async fn invitar() -> Answer<Invite> {
    blocking(|| {
        let home = config::rede_home()?;
        let huella = rede_core::auth::hex(&rede_hub::tls::pin(&home).map_err(|_| {
            io::Error::new(
                ErrorKind::NotFound,
                tr!(
                    "turn on the hub on this device first",
                    "primero enciende el hub en este equipo"
                ),
            )
        })?);
        Ok(Invite {
            codigo: rede_hub::auth::issue_code(&home)?,
            huella,
        })
    })
    .await
}

#[tauri::command]
pub async fn olvidar(nombre: String) -> Answer<()> {
    blocking(move || rede_hub::auth::forget(&config::rede_home()?, &nombre)).await
}
