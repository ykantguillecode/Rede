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
}

fn run(cmd: Cmd) -> std::io::Result<()> {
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
