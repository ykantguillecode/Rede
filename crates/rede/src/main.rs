mod service;

use rede_agent::web::{self, Target};
use rede_core::device;
use rede_core::service::{HubArgs, Role};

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
    /// Start sharing one or more folders
    Share {
        #[arg(required = true)]
        dirs: Vec<PathBuf>,
        /// Name it will be shown as (default: the folder's name; only with a single folder)
        #[arg(long)]
        name: Option<String>,
    },
    /// Stop sharing a folder (nothing is deleted)
    Unshare { name: String },
    /// List shared folders
    List,
    /// Receive files sent from your other devices into this folder (off by default)
    Inbox {
        dir: Option<PathBuf>,
        /// Stop receiving files
        #[arg(long, conflicts_with = "dir")]
        off: bool,
    },
    /// Send files to another device that receives them (asks for the hub password)
    Send {
        /// Name of the device, as `rede devices` shows it on the hub
        device: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Run the hub: it knows which devices exist and what they share
    Hub {
        #[command(flatten)]
        options: service::HubOptions,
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
        role: service::CliRole,
        #[command(flatten)]
        options: service::HubOptions,
        /// Only print the file that would be created
        #[arg(long)]
        print: bool,
    },
    /// Undo `install-service`
    UninstallService { role: service::CliRole },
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
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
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

fn send_files(home: &std::path::Path, device: &str, files: Vec<PathBuf>) -> io::Result<()> {
    let key = device::Key::load(home)?;
    let target = Target {
        pin: key.pin()?,
        addr: key.hub,
    };
    let password = secret(&tr!("Hub password: ", "Contraseña del hub: "))?;
    run_async(async {
        let cookie = web::login(&target, &password).await?;
        let mut failed = Ok(());
        for file in files {
            match web::send_file(&target, &cookie, device, &file, |_| {}).await {
                Ok(name) => println!(
                    "{}",
                    tr!(
                        "sent {} -> {device}: {name}",
                        "enviado {} -> {device}: {name}",
                        file.display()
                    )
                ),
                Err(e) => {
                    failed = Err(io::Error::new(e.kind(), format!("{}: {e}", file.display())));
                    break;
                }
            }
        }
        let _ = web::logout(&target, &cookie).await;
        failed
    })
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
            options,
            no_autostart,
        } => {
            let hub = HubArgs::from(options);
            // Solo a mano (con terminal): el propio servicio y los scripts no se registran.
            if !no_autostart && io::stdin().is_terminal() && !cfg!(windows) {
                // Abierto a la red y sin contraseña no se deja puesto para siempre sin pedirlo.
                if !hub.bind.is_loopback() && !rede_hub::auth::has_password(&home) {
                    println!(
                        "{}",
                        tr!(
                            "Not added to startup: it is open to the network and has no password (`rede password`).",
                            "No lo dejo en el arranque automático: está abierto a la red y sin contraseña (`rede password`)."
                        )
                    );
                } else {
                    // Este proceso ya es el hub: el servicio empieza en el próximo inicio de sesión.
                    service::auto(Role::Hub, &hub, false);
                }
            }
            return run_async(rede_hub::run(hub));
        }
        Cmd::Send { device, files } => return send_files(&home, &device, files),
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
            if !no_autostart && !background && io::stdin().is_terminal() && device::paired(&home) {
                service::auto(Role::Agent, &HubArgs::default(), false);
            }
            if background {
                rede_core::service::background_log()?;
            }
            return run_async(rede_agent::run());
        }
        Cmd::InstallService {
            role,
            options,
            print,
        } => return service::install(role.into(), &options.into(), print),
        Cmd::UninstallService { role } => return service::uninstall(role.into()),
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
                if !no_autostart && rede_core::service::installed(Role::Agent) {
                    // Ya estaba: se reinstala para que arranque con el pase nuevo.
                    if let Err(e) = service::install(Role::Agent, &HubArgs::default(), false) {
                        eprintln!(
                            "{}",
                            tr!(
                                "warning: restart the agent by hand ({e})",
                                "aviso: reinicia el agente a mano ({e})"
                            )
                        );
                    }
                } else if !no_autostart {
                    service::auto(Role::Agent, &HubArgs::default(), true);
                }
                if no_autostart || !rede_core::service::installed(Role::Agent) {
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
        Cmd::Share { dirs, name } => {
            if name.is_some() && dirs.len() > 1 {
                return Err(io::Error::other(tr!(
                    "--name only works with a single folder",
                    "--name solo sirve con una carpeta"
                )));
            }
            let results = match name.as_deref() {
                Some(n) => vec![(
                    dirs[0].clone(),
                    cfg.add_share(&home, &user_home, &dirs[0], Some(n))
                        .map(|(n, _)| n),
                )],
                None => cfg.add_shares(&home, &user_home, &dirs),
            };
            cfg.save(&home)?;
            let mut failed = 0;
            for (dir, result) in results {
                match result {
                    Ok(name) => println!(
                        "{}",
                        tr!(
                            "sharing {} as {name}",
                            "compartiendo {} como {name}",
                            config::display_path(&dir)
                        )
                    ),
                    Err(e) => {
                        failed += 1;
                        eprintln!("{}: {e}", dir.display());
                    }
                }
            }
            if failed > 0 {
                return Err(io::Error::other(tr!(
                    "{failed} folder(s) could not be shared",
                    "no se han podido compartir {failed} carpeta(s)"
                )));
            }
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
        Cmd::Inbox { dir, off } => {
            if off || dir.is_some() {
                cfg.set_inbox(&home, &user_home, dir.as_deref())?;
                cfg.save(&home)?;
            }
            match &cfg.inbox {
                Some(dir) => println!(
                    "{}",
                    tr!(
                        "receiving files in {}",
                        "recibiendo archivos en {}",
                        config::display_path(dir)
                    )
                ),
                None => println!("{}", tr!("not receiving files", "no recibo archivos")),
            }
        }
        _ => unreachable!("el resto se ha atendido antes"),
    }
    Ok(())
}

fn main() -> ExitCode {
    if let Ok(home) = config::rede_home() {
        i18n::reload(&home);
    }
    match run(Cli::parse().cmd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
