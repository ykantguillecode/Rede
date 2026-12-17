mod service;

use clap::{Parser, Subcommand};
use rede_core::config::{self, Config};
use rede_core::discover::{self, Kind};
use std::io::{self, ErrorKind, IsTerminal};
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
        /// Dirección donde escuchar. 127.0.0.1: solo este equipo. 0.0.0.0: toda la red de casa
        #[arg(long, default_value = "127.0.0.1")]
        bind: std::net::IpAddr,
        /// Nombre extra con el que se llegará al hub (puedes repetirlo)
        #[arg(long = "name")]
        names: Vec<String>,
        /// No anunciar el hub en la red local
        #[arg(long)]
        no_mdns: bool,
    },
    /// Busca en la red local hubs y equipos esperando para emparejarse
    Discover,
    /// Arranca el agente: avisa al hub de que este equipo está encendido y qué comparte
    Agent {
        /// (Windows, lo usa el arranque automático) sin ventana, escribiendo en `~/.rede/agent.log`
        #[arg(long, hide = true)]
        background: bool,
    },
    /// Hace que el agente o el hub arranquen solos al iniciar sesión
    InstallService {
        role: service::Role,
        #[arg(long, default_value_t = 7070)]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        bind: std::net::IpAddr,
        #[arg(long = "name")]
        names: Vec<String>,
        /// (Hub) No anunciarlo en la red local
        #[arg(long)]
        no_mdns: bool,
        /// Solo enseña el archivo que se crearía, sin instalar nada
        #[arg(long)]
        print: bool,
    },
    /// Deshace `install-service`
    UninstallService { role: service::Role },
    /// (En el hub) Pone o cambia la contraseña de la web
    Password,
    /// (En el hub) Da un código de un solo uso para emparejar un equipo nuevo
    Invite,
    /// (En el hub) Lista los equipos emparejados
    Devices,
    /// (En el hub) Olvida un equipo: se corta su conexión y deja de verse
    Forget { name: String },
    /// Empareja este equipo con un hub, con el código que dio `rede invite`
    Join {
        /// Dirección del hub, por ejemplo 192.168.1.50:7070. Sin ella (hace falta --fingerprint), se busca en la red local
        hub: Option<String>,
        /// Nombre de este equipo (por defecto, su hostname)
        #[arg(long)]
        name: Option<String>,
        /// Huella del hub (la muestra `rede invite`). Sin ella, se pregunta
        #[arg(long)]
        fingerprint: Option<String>,
    },
}

fn run_async(task: impl Future<Output = io::Result<()>>) -> io::Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = rt.block_on(task);
    // Sin esto, Ctrl-C esperaría a que termine un escaneo de disco a medias.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    result
}

fn ask(prompt: &str) -> io::Result<String> {
    eprint!("{prompt}");
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

/// En un terminal no se ve lo que escribes; desde un script (`echo ... | rede password`) se lee tal cual.
fn secret(prompt: &str) -> io::Result<String> {
    if io::stdin().is_terminal() {
        rpassword::prompt_password(prompt)
    } else {
        ask(prompt)
    }
}

fn password(home: &std::path::Path) -> io::Result<()> {
    let first = secret("Nueva contraseña para la web: ")?;
    if first.chars().count() < 8 {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "usa al menos 8 caracteres",
        ));
    }
    if first != secret("Repítela: ")? {
        return Err(io::Error::new(ErrorKind::InvalidInput, "no coinciden"));
    }
    rede_hub::auth::set_password(home, &first)?;
    println!("Contraseña guardada. Las sesiones abiertas se han cerrado.");
    Ok(())
}

const SEARCH: std::time::Duration = std::time::Duration::from_secs(3);
const NOT_TRUST: &str = "Encontrar no es confiar: emparejar sigue pidiendo código y huella.";

fn discover_all(home: &std::path::Path) -> io::Result<()> {
    eprintln!("buscando...");
    let hubs = discover::browse(Kind::Hub, SEARCH)?;
    let agents = discover::browse(Kind::Agent, SEARCH)?;
    // Solo el hub tiene esta lista; en los demás equipos sale vacía.
    let paired = rede_hub::auth::paired(home).unwrap_or_default();
    println!("Hubs en la red:");
    for hub in &hubs {
        println!("  {}\t{}", hub.name, hub.addr);
    }
    println!("Equipos esperando para emparejarse:");
    for agent in &agents {
        let known = paired.iter().any(|(n, _)| *n == agent.name);
        let note = if known {
            "  (ese nombre ya está emparejado)"
        } else {
            ""
        };
        println!("  {}\t{}{note}", agent.name, agent.addr.ip());
    }
    println!("{NOT_TRUST}");
    Ok(())
}

/// Sin dirección: se prueban los hubs que aparezcan y solo el de la huella dada recibe el código.
/// Cualquiera puede anunciarse, así que aquí no vale preguntar al usuario cuál es.
async fn join_found(home: &std::path::Path, name: Option<String>, pin: &str) -> io::Result<String> {
    eprintln!("buscando el hub en la red...");
    let hubs = discover::browse(Kind::Hub, SEARCH)?;
    if hubs.is_empty() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "no aparece ningún hub (¿cortafuegos?). Escribe su dirección: rede join 192.168.1.50:7070",
        ));
    }
    let code = ask("Código que te dio `rede invite`: ")?;
    let mut last = String::new();
    for hub in hubs {
        let addr = hub.addr.to_string();
        let mut ours = false;
        let confirm = |seen: &str| {
            ours = pin.trim().eq_ignore_ascii_case(seen);
            ours
        };
        let attempt = rede_agent::join(home, &addr, name.clone(), &code, confirm);
        match tokio::time::timeout(std::time::Duration::from_secs(15), attempt).await {
            Ok(Ok(name)) => return Ok(name),
            // Era el hub bueno y ha fallado otra cosa (código caducado...): no seguir probando.
            Ok(Err(e)) if ours => return Err(e),
            Ok(Err(e)) => last = format!("{addr}: {e}"),
            Err(_) => last = format!("{addr}: no contesta"),
        }
    }
    Err(io::Error::new(
        ErrorKind::NotFound,
        format!(
            "no encuentro el hub con esa huella; {last}. Escribe su dirección: rede join 192.168.1.50:7070"
        ),
    ))
}

fn run(cmd: Cmd) -> io::Result<()> {
    // El hub está pensado para la Raspberry o un Linux/Mac siempre encendido.
    if cfg!(windows)
        && matches!(
            cmd,
            Cmd::Hub { .. } | Cmd::Password | Cmd::Invite | Cmd::Devices | Cmd::Forget { .. }
        )
    {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "el hub solo funciona en Linux y macOS (p. ej. la Raspberry); en Windows usa share, join y agent",
        ));
    }
    let home = config::rede_home()?;
    // Antes del bloqueo de la config: unos no terminan nunca y bloquearían a `share`,
    // y los demás toman el bloqueo por su cuenta (pedirlo dos veces seguidas lo atasca).
    let cmd = match cmd {
        Cmd::Hub {
            port,
            bind,
            names,
            no_mdns,
        } => {
            // Solo si se abre a la red.
            if !bind.is_loopback() && !no_mdns {
                let _ = config::hostname()
                    .and_then(|name| discover::advertise_forever(Kind::Hub, name, port, bind))
                    .inspect_err(|e| eprintln!("aviso: no puedo anunciar el hub en la red ({e})"));
            }
            return run_async(rede_hub::serve(bind, port, names));
        }
        Cmd::Discover => return discover_all(&home),
        Cmd::Agent { background } => {
            if background {
                config::create_home(&home)?;
                rede_core::service::detach_console(&home.join("agent.log"))?;
            }
            return run_async(rede_agent::run());
        }
        Cmd::InstallService {
            role,
            port,
            bind,
            names,
            no_mdns,
            print,
        } => {
            let hub = service::HubArgs {
                port,
                bind,
                names,
                no_mdns,
            };
            return service::install(role, hub, print);
        }
        Cmd::UninstallService { role } => return service::uninstall(role),
        Cmd::Password => return password(&home),
        Cmd::Invite => {
            let pin = rede_core::auth::hex(&rede_hub::tls::pin(&home)?);
            let code = rede_hub::auth::issue_code(&home)?;
            println!("Código: {code}  (vale 10 minutos y un solo uso)");
            println!("Huella del hub: {pin}");
            println!("En el otro equipo: rede join --fingerprint {pin}");
            println!(
                "Si no lo encuentra solo: rede join <dirección-del-hub>:7070 --fingerprint {pin}"
            );
            return Ok(());
        }
        Cmd::Devices => {
            let devices = rede_hub::auth::paired(&home)?;
            if devices.is_empty() {
                println!("no hay equipos emparejados");
            }
            for (name, _) in devices {
                println!("{name}");
            }
            return Ok(());
        }
        Cmd::Forget { name } => {
            rede_hub::auth::forget(&home, &name)?;
            println!(
                "{name} olvidado: su conexión se corta en un segundo y su índice ya no se ve."
            );
            return Ok(());
        }
        Cmd::Join {
            hub,
            name,
            fingerprint,
        } => {
            // Mientras dura el emparejamiento, este equipo se deja ver en `rede discover`.
            let _advert = name
                .clone()
                .map_or_else(config::hostname, Ok)
                .and_then(|n| discover::advertise(Kind::Agent, &n, 9, [0, 0, 0, 0].into()))
                .ok();
            let done = |name: String| println!("Emparejado como «{name}». Ahora: rede agent");
            let Some(hub) = hub else {
                let Some(pin) = fingerprint else {
                    return Err(io::Error::new(
                        ErrorKind::InvalidInput,
                        "sin dirección hace falta --fingerprint: usa la línea que muestra `rede invite` en el hub",
                    ));
                };
                return run_async(async {
                    done(join_found(&home, name, &pin).await?);
                    Ok(())
                });
            };
            let code = ask("Código que te dio `rede invite`: ")?;
            let confirm = |seen: &str| match &fingerprint {
                Some(f) => f.trim().eq_ignore_ascii_case(seen),
                None if io::stdin().is_terminal() => {
                    // Teclear la huella evita aceptarla pulsando "s" sin leerla. No se enseña la que ve
                    // este equipo para que no se copie de ahí, y 16 caracteres no se pueden falsificar.
                    ask("Escribe los 16 últimos caracteres de la huella que muestra `rede invite` en el hub: ")
                        .is_ok_and(|a| a.len() == 16 && seen.ends_with(&a.to_ascii_lowercase()))
                }
                None => false,
            };
            return run_async(async {
                let name = rede_agent::join(&home, &hub, name, &code, confirm).await?;
                done(name);
                Ok(())
            });
        }
        other => other,
    };
    let user_home = config::user_home()?;
    let _lock = config::lock(&home)?;
    let mut cfg = Config::load(&home, &user_home)?;
    match cmd {
        Cmd::Share { dir, name } => {
            let (name, dir) = cfg.add_share(&home, &user_home, &dir, name.as_deref())?;
            cfg.save(&home)?;
            println!("compartiendo {} como {name}", config::display_path(&dir));
        }
        Cmd::Unshare { name } => {
            cfg.remove_share(&name)?;
            cfg.save(&home)?;
            println!("{name} ya no se comparte");
        }
        Cmd::List if cfg.shares.is_empty() => println!("no hay carpetas compartidas"),
        Cmd::List => {
            for (name, dir) in &cfg.shares {
                println!("{name}\t{}", config::display_path(dir));
            }
        }
        _ => unreachable!("el resto se ha atendido antes"),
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
