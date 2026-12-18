mod service;

use clap::{Parser, Subcommand};
use rede_core::config::{self, Config};
use rede_core::discover::{self, Kind};
use rede_core::i18n;
use rede_core::tr;
use std::io::{self, ErrorKind, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(version, about = "Share folders across your computers")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start sharing a folder
    Share {
        dir: PathBuf,
        /// Name it will be shown as (default: the folder's name)
        #[arg(long)]
        name: Option<String>,
    },
    /// Stop sharing a folder (nothing is deleted)
    Unshare { name: String },
    /// List shared folders
    List,
    /// Run the hub: it knows which devices exist and what they share
    Hub {
        #[arg(long, default_value_t = 7070)]
        port: u16,
        /// Address to listen on. 127.0.0.1: this device only. 0.0.0.0: your whole home network
        #[arg(long, default_value = "127.0.0.1")]
        bind: std::net::IpAddr,
        /// Extra name the hub will be reached by (repeatable)
        #[arg(long = "name")]
        names: Vec<String>,
        /// Do not announce the hub on the local network
        #[arg(long)]
        no_mdns: bool,
        /// Do not add it to startup on the first run
        #[arg(long)]
        no_autostart: bool,
    },
    /// Change the language of messages and app: en or es
    Language {
        #[arg(value_parser = ["en", "es"])]
        lang: String,
    },
    /// Look for hubs and devices waiting to be paired on the local network
    Discover,
    /// Run the agent: tells the hub this device is on and what it shares
    Agent {
        /// (Windows autostart) no window, logs to `~/.rede/agent.log`
        #[arg(long, hide = true)]
        background: bool,
        /// Do not add it to startup on the first run
        #[arg(long)]
        no_autostart: bool,
    },
    /// Make the agent or the hub start at login
    InstallService {
        role: service::Role,
        #[arg(long, default_value_t = 7070)]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        bind: std::net::IpAddr,
        #[arg(long = "name")]
        names: Vec<String>,
        /// (Hub) Do not announce it on the local network
        #[arg(long)]
        no_mdns: bool,
        /// Only print the file that would be created
        #[arg(long)]
        print: bool,
    },
    /// Undo `install-service`
    UninstallService { role: service::Role },
    /// (On the hub) Set or change the web password
    Password,
    /// (On the hub) Get a single-use code to pair a new device
    Invite,
    /// (On the hub) List paired devices
    Devices,
    /// (On the hub) Forget a device: it is disconnected and hidden
    Forget { name: String },
    /// Pair this device with a hub: asks for the code from `rede invite` and the hub password
    Join {
        /// Hub address, e.g. 192.168.1.50:7070. Without it the local network is searched
        hub: Option<String>,
        /// Name of this device (default: its hostname)
        #[arg(long)]
        name: Option<String>,
        /// Only on the hub device itself: pair with code and fingerprint, no password
        #[arg(long)]
        fingerprint: Option<String>,
        /// Do not start the agent afterwards nor add it to startup
        #[arg(long)]
        no_autostart: bool,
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
    let first = secret(&tr!(
        "New password for the web page (8 characters or more): ",
        "Nueva contraseña para la web (8 caracteres o más): "
    ))?;
    if first != secret(&tr!("Repeat it: ", "Repítela: "))? {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            tr!("they do not match", "no coinciden"),
        ));
    }
    rede_hub::auth::set_password(home, &first)?;
    println!(
        "{}",
        tr!(
            "Password saved. Open sessions have been closed.",
            "Contraseña guardada. Las sesiones abiertas se han cerrado."
        )
    );
    Ok(())
}

const SEARCH: std::time::Duration = std::time::Duration::from_secs(3);

fn discover_all(home: &std::path::Path) -> io::Result<()> {
    eprintln!("{}", tr!("searching...", "buscando..."));
    let hubs = discover::browse(Kind::Hub, SEARCH)?;
    let agents = discover::browse(Kind::Agent, SEARCH)?;
    // Solo el hub tiene esta lista; en los demás equipos sale vacía.
    let paired = rede_hub::auth::paired(home).unwrap_or_default();
    println!("{}", tr!("Hubs on the network:", "Hubs en la red:"));
    for hub in &hubs {
        println!("  {}\t{}", hub.name, hub.addr);
    }
    println!(
        "{}",
        tr!(
            "Devices waiting to be paired:",
            "Equipos esperando para emparejarse:"
        )
    );
    for agent in &agents {
        let known = paired.iter().any(|(n, _)| *n == agent.name);
        let note = if known {
            tr!(
                "  (that name is already paired)",
                "  (ese nombre ya está emparejado)"
            )
        } else {
            String::new()
        };
        println!("  {}\t{}{note}", agent.name, agent.addr.ip());
    }
    println!(
        "{}",
        tr!(
            "Found is not trusted: pairing checks the code before sending the password.",
            "Encontrar no es confiar: al emparejar se comprueba el código antes de enviar la contraseña."
        )
    );
    Ok(())
}

fn paired(home: &std::path::Path) -> bool {
    home.join("agent.json").exists()
}

/// El agente no lleva opciones de hub.
fn no_hub() -> service::HubArgs {
    service::HubArgs {
        port: 7070,
        bind: [127, 0, 0, 1].into(),
        names: Vec::new(),
        no_mdns: false,
    }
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
            tr!(
                "the hub only runs on Linux and macOS (e.g. a Raspberry); on Windows use share, join and agent",
                "el hub solo funciona en Linux y macOS (p. ej. la Raspberry); en Windows usa share, join y agent"
            ),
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
            no_autostart,
        } => {
            // Solo a mano (con terminal): el propio servicio y los scripts no se registran.
            if !no_autostart && io::stdin().is_terminal() && !cfg!(windows) {
                // Abierto a la red y sin contraseña no se deja puesto para siempre sin pedirlo.
                if !bind.is_loopback() && !rede_hub::auth::has_password(&home) {
                    println!(
                        "{}",
                        tr!(
                            "Not added to startup: it is open to the network and has no password (`rede password`).",
                            "No lo dejo en el arranque automático: está abierto a la red y sin contraseña (`rede password`)."
                        )
                    );
                } else {
                    let hub = service::HubArgs {
                        port,
                        bind,
                        names: names.clone(),
                        no_mdns,
                    };
                    // Este proceso ya es el hub: el servicio empieza en el próximo inicio de sesión.
                    service::auto(service::Role::Hub, hub, false);
                }
            }
            // Solo si se abre a la red.
            if !bind.is_loopback() && !no_mdns {
                let _ = config::hostname()
                    .and_then(|name| discover::advertise_forever(Kind::Hub, name, port, bind))
                    .inspect_err(|e| {
                        eprintln!(
                            "{}",
                            tr!(
                                "warning: cannot announce the hub on the network ({e})",
                                "aviso: no puedo anunciar el hub en la red ({e})"
                            )
                        )
                    });
            }
            return run_async(rede_hub::serve(bind, port, names));
        }
        Cmd::Discover => return discover_all(&home),
        Cmd::Language { lang } => {
            let mut settings = i18n::load(&home);
            settings.lang = lang;
            return i18n::save(&home, &settings);
        }
        Cmd::Agent {
            background,
            no_autostart,
        } => {
            if !no_autostart && !background && io::stdin().is_terminal() && paired(&home) {
                service::auto(service::Role::Agent, no_hub(), false);
            }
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
            println!(
                "{}",
                tr!(
                    "Code: {code}  (valid for 10 minutes, single use)",
                    "Código: {code}  (vale 10 minutos y un solo uso)"
                )
            );
            println!(
                "{}",
                tr!(
                    "On the other device: rede join   (it asks for this code and the hub password)",
                    "En el otro equipo: rede join   (pide este código y la contraseña del hub)"
                )
            );
            println!(
                "{}",
                tr!(
                    "If it does not find the hub: rede join <hub-address>:7070",
                    "Si no encuentra el hub solo: rede join <dirección-del-hub>:7070"
                )
            );
            if !rede_hub::auth::has_password(&home) {
                println!(
                    "{}",
                    tr!(
                        "First set the hub password: rede password",
                        "Antes ponle contraseña al hub: rede password"
                    )
                );
            }
            println!("{}", tr!("Hub fingerprint: {pin}", "Huella del hub: {pin}"));
            return Ok(());
        }
        Cmd::Devices => {
            let devices = rede_hub::auth::paired(&home)?;
            if devices.is_empty() {
                println!("{}", tr!("no paired devices", "no hay equipos emparejados"));
            }
            for (name, _) in devices {
                println!("{name}");
            }
            return Ok(());
        }
        Cmd::Forget { name } => {
            rede_hub::auth::forget(&home, &name)?;
            println!(
                "{}",
                tr!(
                    "{name} forgotten: its connection drops within a second and its file list is gone.",
                    "{name} olvidado: su conexión se corta en un segundo y su índice ya no se ve."
                )
            );
            return Ok(());
        }
        Cmd::Join {
            hub,
            name,
            fingerprint,
            no_autostart,
        } => {
            // Mientras dura el emparejamiento, este equipo se deja ver en `rede discover`.
            let _advert = name
                .clone()
                .map_or_else(config::hostname, Ok)
                .and_then(|n| discover::advertise(Kind::Agent, &n, 9, [0, 0, 0, 0].into()))
                .ok();
            let done = |name: String| {
                println!(
                    "{}",
                    tr!("Paired as «{name}».", "Emparejado como «{name}».")
                );
                if !no_autostart && rede_core::service::installed("agent") {
                    // Ya estaba: se reinstala para que arranque con el pase nuevo.
                    if let Err(e) = service::install(service::Role::Agent, no_hub(), false) {
                        eprintln!(
                            "{}",
                            tr!(
                                "warning: restart the agent by hand ({e})",
                                "aviso: reinicia el agente a mano ({e})"
                            )
                        );
                    }
                } else if !no_autostart {
                    service::auto(service::Role::Agent, no_hub(), true);
                }
                if no_autostart || !rede_core::service::installed("agent") {
                    println!("{}", tr!("Now run: rede agent", "Ahora: rede agent"));
                }
            };
            let search = || {
                eprintln!(
                    "{}",
                    tr!(
                        "looking for the hub on the network...",
                        "buscando el hub en la red..."
                    )
                );
                let hubs = discover::browse(Kind::Hub, SEARCH)?;
                if hubs.is_empty() {
                    return Err(io::Error::new(
                        ErrorKind::NotFound,
                        tr!(
                            "no hub found (firewall?). Type its address: rede join 192.168.1.50:7070",
                            "no aparece ningún hub (¿cortafuegos?). Escribe su dirección: rede join 192.168.1.50:7070"
                        ),
                    ));
                }
                Ok(hubs)
            };
            let code = ask(&tr!(
                "Code from `rede invite`: ",
                "Código que te dio `rede invite`: "
            ))?;
            // Con huella, como siempre; sin ella, con la contraseña del hub.
            let Some(pin) = fingerprint else {
                let password = secret(&tr!("Hub password: ", "Contraseña del hub: "))?;
                return match hub {
                    Some(hub) => run_async(async {
                        done(rede_agent::pair(&home, &hub, name, &code, &password).await?);
                        Ok(())
                    }),
                    None => {
                        let hubs = search()?;
                        run_async(async {
                            done(
                                rede_agent::pair_found(&home, &hubs, name, &code, &password)
                                    .await?,
                            );
                            Ok(())
                        })
                    }
                };
            };
            let Some(hub) = hub else {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    tr!(
                        "--fingerprint only works on the hub device: rede join localhost:7070 --fingerprint ...",
                        "--fingerprint solo vale en el equipo del hub: rede join localhost:7070 --fingerprint ..."
                    ),
                ));
            };
            return run_async(async {
                let confirm = |seen: &str| pin.trim().eq_ignore_ascii_case(seen);
                done(rede_agent::join(&home, &hub, name, &code, confirm).await?);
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
            println!(
                "{}",
                tr!(
                    "sharing {} as {name}",
                    "compartiendo {} como {name}",
                    config::display_path(&dir)
                )
            );
        }
        Cmd::Unshare { name } => {
            cfg.remove_share(&name)?;
            cfg.save(&home)?;
            println!(
                "{}",
                tr!("{name} is no longer shared", "{name} ya no se comparte")
            );
        }
        Cmd::List if cfg.shares.is_empty() => println!(
            "{}",
            tr!("no shared folders", "no hay carpetas compartidas")
        ),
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
    i18n::reload();
    match run(Cli::parse().cmd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
