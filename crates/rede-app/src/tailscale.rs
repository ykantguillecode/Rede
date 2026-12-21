//! Tailscale: ¿está instalado y conectado, y el hub de este equipo sale de casa? Solo se lee lo que
//! dice `tailscale status`; configurar toca únicamente el hub (escuchar en la red y poner su nombre en
//! el certificado), nunca la cuenta ni el router.

use crate::commands::{blocking, expose_hub};
use rede_core::config;
use rede_core::service;
use rede_core::tr;
use serde::Serialize;
use std::io;
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

#[derive(Serialize, Default, Debug, PartialEq)]
pub struct Tailscale {
    instalado: bool,
    conectado: bool,
    /// `Running`, `Stopped`, `NeedsLogin`...: lo que dice Tailscale.
    estado: String,
    ip: Option<String>,
    /// El nombre MagicDNS sin el punto del final.
    nombre: Option<String>,
    hub_instalado: bool,
    hub_en_red: bool,
    hub_clave: bool,
    hub_nombre: bool,
    puerto: u16,
}

/// `(estado, ip, nombre)` de la salida JSON de `tailscale status --json`.
fn parse(json: &str) -> Option<(String, Option<String>, Option<String>)> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let state = v["BackendState"].as_str()?.to_owned();
    let ip = v["Self"]["TailscaleIPs"]
        .as_array()?
        .iter()
        .filter_map(|i| i.as_str())
        .find(|i| !i.contains(':'))
        .map(str::to_owned);
    let name = v["Self"]["DNSName"]
        .as_str()
        .map(|n| n.trim_end_matches('.').to_owned())
        .filter(|n| !n.is_empty());
    Some((state, ip, name))
}

const PROGRAMS: [&str; 3] = [
    "tailscale",
    "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
    r"C:\Program Files\Tailscale\tailscale.exe",
];

/// `None`: no hay Tailscale. `Some(salida)`: está, y esto es lo que contestó (puede estar vacío).
fn ask() -> Option<String> {
    for program in PROGRAMS {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut command = Command::new(program);
            command.args(["status", "--json"]);
            #[cfg(windows)]
            {
                use std::os::windows::process::CommandExt;
                command.creation_flags(0x0800_0000); // sin ventana de consola
            }
            let _ = tx.send(command.output());
        });
        // shortcut: si no contesta en 5 s se da por parado; el proceso se queda hasta que acabe.
        match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(out)) => return Some(String::from_utf8_lossy(&out.stdout).into_owned()),
            Ok(Err(e)) if e.kind() == io::ErrorKind::NotFound => {}
            _ => return Some(String::new()),
        }
    }
    None
}

fn read() -> Tailscale {
    let mut ts = Tailscale {
        puerto: service::installed_hub().map_or(service::PORT, |h| h.port),
        ..Tailscale::default()
    };
    if let Some(out) = ask() {
        ts.instalado = true;
        if let Some((state, ip, name)) = parse(&out) {
            ts.conectado = state == "Running";
            ts.estado = state;
            ts.ip = ip;
            ts.nombre = name;
        }
    }
    if let Some(hub) = service::installed_hub() {
        ts.hub_instalado = true;
        ts.hub_en_red = !hub.bind.is_loopback();
        ts.hub_nombre = ts
            .nombre
            .as_ref()
            .is_none_or(|n| hub.names.iter().any(|h| h.eq_ignore_ascii_case(n)));
    }
    ts.hub_clave = config::rede_home().is_ok_and(|h| rede_hub::auth::has_password(&h));
    ts
}

#[tauri::command]
pub async fn tailscale() -> Result<Tailscale, String> {
    blocking(|| Ok(read())).await
}

/// Deja el hub listo para entrar por Tailscale: escuchando en la red y con el nombre de Tailscale en
/// el certificado. Si ya estaba, lo reinicia (así el certificado recoge la IP de Tailscale).
#[tauri::command]
pub async fn tailscale_configurar() -> Result<String, String> {
    blocking(|| {
        let ts = read();
        let fail = |text: String| Err(io::Error::new(io::ErrorKind::InvalidInput, text));
        if !ts.instalado {
            return fail(tr!(
                "Tailscale is not installed on this device",
                "Tailscale no está instalado en este equipo"
            ));
        }
        if !ts.conectado {
            return fail(tr!(
                "Tailscale is not connected: open Tailscale and sign in",
                "Tailscale no está conectado: ábrelo e inicia sesión"
            ));
        }
        if !ts.hub_instalado {
            return fail(tr!(
                "turn on the hub first (Hub tab)",
                "primero enciende el hub (pestaña Hub)"
            ));
        }
        if !ts.hub_clave {
            return fail(tr!(
                "set a web password first",
                "primero ponle una contraseña a la web"
            ));
        }
        expose_hub(ts.nombre.as_deref())?;
        let host = ts.nombre.or(ts.ip).unwrap_or_default();
        let port = ts.puerto;
        Ok(tr!(
            "Ready. From outside home: https://{host}:{port}",
            "Listo. Desde fuera de casa: https://{host}:{port}"
        ))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lee_el_estado_de_tailscale() {
        let json = r#"{"BackendState":"Running","Self":{"DNSName":"pi.tu-red.ts.net.","TailscaleIPs":["fd7a::1","100.101.102.103"]}}"#;
        assert_eq!(
            parse(json),
            Some((
                "Running".into(),
                Some("100.101.102.103".into()),
                Some("pi.tu-red.ts.net".into())
            ))
        );
        let parado = r#"{"BackendState":"NeedsLogin","Self":{"DNSName":"","TailscaleIPs":[]}}"#;
        assert_eq!(parse(parado), Some(("NeedsLogin".into(), None, None)));
        assert_eq!(parse("no es json"), None);
    }
}
