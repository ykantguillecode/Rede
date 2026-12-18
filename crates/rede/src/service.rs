//! `rede install-service` / `uninstall-service`: que el agente o el hub arranquen solos.
//! Siempre por usuario: el agente necesita tus carpetas y tu `~/.rede`.

use rede_core::service::{self, HubArgs, PORT, Role};
use rede_core::tr;
use std::io;
use std::net::IpAddr;
use std::path::PathBuf;

#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum CliRole {
    Agent,
    Hub,
}

impl From<CliRole> for Role {
    fn from(role: CliRole) -> Role {
        match role {
            CliRole::Agent => Role::Agent,
            CliRole::Hub => Role::Hub,
        }
    }
}

#[derive(clap::Args)]
pub struct HubOptions {
    #[arg(long, default_value_t = PORT)]
    port: u16,
    /// Address to listen on. 127.0.0.1: this device only. 0.0.0.0: your whole home network
    #[arg(long, default_value = "127.0.0.1")]
    bind: IpAddr,
    /// Extra name the hub will be reached by (repeatable)
    #[arg(long = "name")]
    names: Vec<String>,
    /// Do not announce the hub on the local network
    #[arg(long)]
    no_mdns: bool,
}

impl From<HubOptions> for HubArgs {
    fn from(o: HubOptions) -> HubArgs {
        HubArgs {
            port: o.port,
            bind: o.bind,
            names: o.names,
            no_mdns: o.no_mdns,
        }
    }
}

fn exe() -> io::Result<PathBuf> {
    std::env::current_exe()?.canonicalize()
}

fn options(role: Role, hub: &HubArgs) -> Vec<String> {
    match role {
        Role::Agent => service::agent_args(),
        Role::Hub => hub.to_args(),
    }
}

pub fn install(role: Role, hub: &HubArgs, print: bool) -> io::Result<()> {
    service::install(role, &exe()?, &options(role, hub), print, true)
}

/// Tras la primera ejecución a mano (o al emparejar), que arranque solo. No es fatal si falla.
pub fn auto(role: Role, hub: &HubArgs, start: bool) {
    let done = exe().and_then(|exe| service::auto_install(role, &exe, &options(role, hub), start));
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
    service::uninstall(role)?;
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
