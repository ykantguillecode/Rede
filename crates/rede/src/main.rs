use clap::{Parser, Subcommand};
use rede_core::config::{self, Config};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(version, about = "Comparte carpetas entre tus ordenadores")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Empieza a compartir una carpeta
    Share {
        dir: PathBuf,
        /// Nombre con el que se verá (por defecto, el de la carpeta)
        #[arg(long)]
        name: Option<String>,
    },
    /// Deja de compartir una carpeta (no borra nada del disco)
    Unshare { name: String },
    /// Lista las carpetas compartidas
    List,
    /// Arranca el hub: el que sabe qué equipos hay y qué comparten
    Hub {
        #[arg(long, default_value_t = 7070)]
        port: u16,
    },
    /// Arranca el agente: avisa al hub de que este equipo está encendido y qué comparte
    Agent {
        /// Dirección del hub (por defecto, la de config.toml o 127.0.0.1:7070)
        #[arg(long)]
        hub: Option<String>,
        /// Nombre de este equipo (por defecto, el de config.toml o el hostname)
        #[arg(long)]
        name: Option<String>,
    },
}

fn run_async(task: impl Future<Output = std::io::Result<()>>) -> std::io::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(task);
    // Sin esto, Ctrl-C esperaría a que termine un escaneo de disco a medias.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}

fn run(cmd: Cmd) -> std::io::Result<()> {
    // Antes del bloqueo de la config: estos dos no terminan nunca y bloquearían a `share`.
    let cmd = match cmd {
        Cmd::Hub { port } => return run_async(rede_hub::serve(port)),
        Cmd::Agent { hub, name } => return run_async(rede_agent::run(hub, name)),
        other => other,
    };
    let home = config::rede_home()?;
    let user_home = config::user_home()?;
    let _lock = config::lock(&home)?;
    let mut cfg = Config::load(&home, &user_home)?;
    match cmd {
        Cmd::Share { dir, name } => {
            let (name, dir) = cfg.add_share(&home, &user_home, &dir, name.as_deref())?;
            cfg.save(&home)?;
            println!("compartiendo {} como {name}", dir.display());
        }
        Cmd::Unshare { name } => {
            cfg.remove_share(&name)?;
            cfg.save(&home)?;
            println!("{name} ya no se comparte");
        }
        Cmd::Hub { .. } | Cmd::Agent { .. } => unreachable!(),
        Cmd::List if cfg.shares.is_empty() => println!("no hay carpetas compartidas"),
        Cmd::List => {
            for (name, dir) in &cfg.shares {
                println!("{name}\t{}", dir.display());
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Cli::parse().cmd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
