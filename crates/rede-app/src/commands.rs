//! Lo que la web puede pedir. Todo corre fuera del hilo de la ventana (buscar tarda, Argon2 tarda,
//! y el selector de carpetas se atasca si se llama desde él en macOS).

use crate::PORT;
use rede_core::config::{self, Config};
use rede_core::discover::{self, Kind};
use rede_core::service;
use serde::Serialize;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::time::Duration;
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
    windows: bool,
    /// Dirección del hub con el que está emparejado. Del `agent.json` no sale nada más.
    hub_emparejado: Option<String>,
    agente: Role,
    hub: Role,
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
        let hub_emparejado = std::fs::read(home.join("agent.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .and_then(|v| v["hub"].as_str().map(str::to_owned));
        Ok(State {
            windows: cfg!(windows),
            hub_emparejado,
            agente: role("agent"),
            hub: role("hub"),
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

/// Reinicia el servicio para que use el emparejamiento nuevo. Si falla, el emparejamiento ya está
/// hecho: se avisa sin darlo por fallido (repetirlo diría que el nombre ya existe).
fn restart_agent(name: String) -> String {
    if service::installed("agent")
        && let Err(e) = start("agent", false)
    {
        return format!("{name} (pero no he podido reiniciar el agente: {e})");
    }
    name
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
        Ok(restart_agent(result?))
    })
    .await
}

/// Hub y agente en el mismo equipo: la huella se lee del disco, así que no hay nada que teclear.
#[tauri::command]
pub async fn emparejar_aqui() -> Answer<String> {
    blocking(|| {
        let home = config::rede_home()?;
        let pin = rede_core::auth::hex(&rede_hub::tls::pin(&home)?);
        let code = rede_hub::auth::issue_code(&home)?;
        let addr = format!("127.0.0.1:{PORT}");
        let name =
            tauri::async_runtime::block_on(rede_agent::join(&home, &addr, None, &code, |seen| {
                seen == pin
            }))?;
        Ok(restart_agent(name))
    })
    .await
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
    let exe = std::env::current_exe()?.canonicalize()?;
    let mut args = vec![name.to_owned()];
    if name == "hub" {
        let bind = if network { "0.0.0.0" } else { "127.0.0.1" };
        args.extend(["--bind".into(), bind.into()]);
    } else if cfg!(windows) {
        args.push("--background".into());
    }
    service::install(name, &exe, &args, false)
}

#[tauri::command]
pub async fn activar(rol: String, encender: bool, red: bool) -> Answer<()> {
    blocking(move || {
        if rol != "agent" && rol != "hub" {
            return Err(io::Error::new(ErrorKind::InvalidInput, "rol desconocido"));
        }
        if encender {
            if rol == "hub" && red && !rede_hub::auth::has_password(&config::rede_home()?) {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    "antes de abrirlo a la red, ponle una contraseña a la web",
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
                "primero enciende el hub en este equipo",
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
