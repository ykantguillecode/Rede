//! `rede install-service` / `uninstall-service`: que el agente o el hub arranquen solos.
//! Siempre por usuario: el agente necesita tus carpetas y tu `~/.rede`.

use rede_core::service;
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
    service::install(role.name(), &exe, &arguments(role, &hub), print)
}

pub fn uninstall(role: Role) -> io::Result<()> {
    service::uninstall(role.name())?;
    println!("{} ya no arranca solo.", role.name());
    Ok(())
}
