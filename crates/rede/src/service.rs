//! `rede install-service` / `uninstall-service`: que el agente o el hub arranquen solos.
//! Siempre por usuario: el agente necesita tus carpetas y tu `~/.rede`.

use rede_core::service;
use rede_core::tr;
use std::io;
use std::net::IpAddr;

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum Role {
    Agent,
    Hub,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Agent => "agent",
            Role::Hub => "hub",
        }
    }
}

pub struct HubArgs {
    pub port: u16,
    pub bind: IpAddr,
    pub names: Vec<String>,
    pub no_mdns: bool,
}

fn arguments(role: Role, hub: &HubArgs) -> Vec<String> {
    let mut args = vec![role.name().to_owned()];
    match role {
        // En Windows, sin ventana de consola.
        Role::Agent if cfg!(windows) => args.push("--background".into()),
        Role::Agent => {}
        Role::Hub => {
            args.extend([
                "--port".into(),
                hub.port.to_string(),
                "--bind".into(),
                hub.bind.to_string(),
            ]);
            if hub.no_mdns {
                args.push("--no-mdns".into());
            }
            for name in &hub.names {
                args.extend(["--name".into(), name.clone()]);
            }
        }
    }
    args
}

pub fn install(role: Role, hub: HubArgs, print: bool) -> io::Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    service::install(role.name(), &exe, &arguments(role, &hub), print, true)
}

/// Tras la primera ejecución a mano (o al emparejar), que arranque solo. No es fatal si falla.
pub fn auto(role: Role, hub: HubArgs, start: bool) {
    let done = std::env::current_exe()
        .and_then(|e| e.canonicalize())
        .and_then(|exe| service::auto_install(role.name(), &exe, &arguments(role, &hub), start));
    match done {
        Ok(true) => println!(
            "{}",
            tr!(
                "From now on it starts at login (to undo: rede uninstall-service {}).",
                "A partir de ahora arranca solo al iniciar sesión (para quitarlo: rede uninstall-service {}).",
                role.name()
            )
        ),
        Ok(false) => {}
        Err(e) => eprintln!(
            "{}",
            tr!(
                "warning: could not add it to startup: {e}",
                "aviso: no he podido dejarlo en el arranque automático: {e}"
            )
        ),
    }
}

pub fn uninstall(role: Role) -> io::Result<()> {
    service::uninstall(role.name())?;
    println!(
        "{}",
        tr!(
            "{} no longer starts on its own.",
            "{} ya no arranca solo.",
            role.name()
        )
    );
    Ok(())
}
