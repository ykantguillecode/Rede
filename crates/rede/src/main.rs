mod briefcase;
mod service;

use rede_agent::outbox;
use rede_agent::web::{self, Target};
use rede_core::desktop::{self, Desktop};
use rede_core::device;
use rede_core::service::{HubArgs, Role};

use clap::{Parser, Subcommand};
use rede_core::config::{self, Config};
use rede_core::discover::{self, Kind};
use rede_core::i18n;
use rede_core::protocol::{self, DeviceView};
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
    /// Time a download from another device with 1, 2 and 4 parts (asks for the hub password)
    Bench {
        /// Name of the device, as `rede devices` shows it on the hub
        device: String,
        /// Shared folder and file inside it, e.g. videos/trip/big.mp4
        file: String,
        /// Times each case is repeated; the median is reported
        #[arg(long, default_value_t = 5, value_parser = clap::value_parser!(u8).range(1..=50))]
        runs: u8,
        /// Where to write the downloaded copies (each one is deleted right after)
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Let other devices search inside your shared files (off by default)
    Index {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Search inside the files of your devices that have indexing on (asks for the hub password)
    Search {
        #[arg(required = true)]
        words: Vec<String>,
    },
    /// Keep a folder equal on two devices, updating when you say so
    #[command(subcommand)]
    Briefcase(BriefcaseCmd),
    /// List the files waiting for a device that is off
    Outbox {
        /// Remove one of them from the queue
        #[arg(long, value_name = "ID")]
        cancel: Option<String>,
    },
    /// Add "Send with Rede" to the file manager (without a target: list them)
    Integrate {
        /// kde, plasmoid, nautilus or nemo on Linux; explorer on Windows; finder on macOS
        target: Option<String>,
        /// Uninstall it
        #[arg(long, requires = "target")]
        remove: bool,
    },
    /// Show the state of this device's agent
    Status {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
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

#[derive(Subcommand)]
enum BriefcaseCmd {
    /// On the device with the original: start a briefcase with another device
    Add {
        dir: PathBuf,
        /// The other device, as `rede devices` shows it on the hub
        device: String,
    },
    /// On the other device: choose where its copy goes, with the code `add` printed
    Accept {
        code: String,
        dir: PathBuf,
        /// The device with the original
        device: String,
    },
    /// List the briefcases of this device
    List,
    /// Show what an update would do, without changing anything (asks for the hub password)
    Status {
        /// Its code (the first letters are enough) or its folder name
        briefcase: String,
    },
    /// Make both folders equal, after showing what will happen (asks for the hub password)
    Update {
        /// Its code (the first letters are enough) or its folder name
        briefcase: String,
        /// Do not ask before applying
        #[arg(long)]
        yes: bool,
        /// Confirm that many files may go to the trash
        #[arg(long)]
        allow_deletions: bool,
    },
    /// Stop keeping a folder equal (your files are not deleted)
    Remove {
        /// Its code (the first letters are enough) or its folder name
        briefcase: String,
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
        let devices: Vec<DeviceView> =
            web::get_json(&target, &cookie, protocol::DEVICES_PATH, 1 << 20).await?;
        if devices.iter().any(|d| d.name == device && !d.online) {
            let queued = queue_files(home, &target, &cookie, device, &files).await;
            let _ = web::logout(&target, &cookie).await;
            return queued;
        }
        let mut failed = Ok(());
        for file in files {
            let start = std::time::Instant::now();
            match web::send_file(&target, &cookie, device, &file, |_| {}).await {
                Ok(name) => {
                    let bytes = std::fs::metadata(&file).map_or(0, |m| m.len());
                    let speed = bytes as f64 / 1e6 / start.elapsed().as_secs_f64().max(0.001);
                    println!(
                        "{}",
                        tr!(
                            "sent {} -> {device}: {name} ({speed:.1} MB/s)",
                            "enviado {} -> {device}: {name} ({speed:.1} MB/s)",
                            file.display()
                        )
                    )
                }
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

fn search(home: &std::path::Path, query: &str) -> io::Result<()> {
    if rede_core::text::terms(query).is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            tr!(
                "type a word of two letters or more (256 bytes at most)",
                "escribe una palabra de dos letras o más (256 bytes como mucho)"
            ),
        ));
    }
    let key = device::Key::load(home)?;
    let target = Target {
        pin: key.pin()?,
        addr: key.hub,
    };
    let password = secret(&tr!("Hub password: ", "Contraseña del hub: "))?;
    run_async(async {
        let cookie = web::login(&target, &password).await?;
        let path = format!("{}?q={}", protocol::SEARCH_PATH, web::encode(query));
        let found =
            web::get_json::<protocol::SearchResults>(&target, &cookie, &path, 4 << 20).await;
        let _ = web::logout(&target, &cookie).await;
        let found = found?;
        // Los nombres vienen de otros equipos: nada de órdenes para el terminal.
        let clean = |s: &str| s.replace(char::is_control, "?");
        for hit in &found.hits {
            println!(
                "{}\t{}/{}",
                clean(&hit.device),
                clean(&hit.share),
                clean(&hit.path)
            );
        }
        if found.hits.is_empty() {
            println!("{}", tr!("nothing found", "no hay nada"));
        }
        if !found.skipped.is_empty() {
            let names = clean(&found.skipped.join(", "));
            println!(
                "{}",
                tr!(
                    "not searched (off, old or not indexing): {names}",
                    "sin mirar (apagados, antiguos o sin índice): {names}"
                )
            );
        }
        Ok(())
    })
}

fn bench(
    home: &std::path::Path,
    device: &str,
    file: &str,
    runs: u8,
    dir: &std::path::Path,
) -> io::Result<()> {
    let key = device::Key::load(home)?;
    let target = Target {
        pin: key.pin()?,
        addr: key.hub,
    };
    let password = secret(&tr!("Hub password: ", "Contraseña del hub: "))?;
    run_async(async {
        let cookie = web::login(&target, &password).await?;
        let done = measure(&target, &cookie, device, file, runs, dir).await;
        let _ = web::logout(&target, &cookie).await;
        done
    })
}

async fn measure(
    target: &Target,
    cookie: &str,
    device: &str,
    file: &str,
    runs: u8,
    dir: &std::path::Path,
) -> io::Result<()> {
    let missing = || {
        io::Error::new(
            ErrorKind::NotFound,
            tr!(
                "{device} does not share {file}",
                "{device} no comparte {file}"
            ),
        )
    };
    let list = format!("{}/{}", protocol::FILES_PATH, web::encode(device));
    let shares: protocol::Shares = web::get_json(target, cookie, &list, 64 << 20).await?;
    let (share, path) = file.split_once('/').ok_or_else(missing)?;
    let size = shares
        .get(share)
        .and_then(|files| files.iter().find(|f| f.path == path))
        .map(|f| f.size)
        .filter(|&size| size >= web::MAX_WAYS as u64)
        .ok_or_else(missing)?;
    let parts: Vec<String> = [device]
        .into_iter()
        .chain(file.split('/'))
        .map(web::encode)
        .collect();
    let url = format!("{}/{}", protocol::DOWNLOAD_PATH, parts.join("/"));
    // Que el otro equipo tenga ya la huella: si no, la primera vuelta pagaría el calcularla.
    web::same_file(target, cookie, &url, &[], size).await?;
    let copy = dir.join(format!(".rede-bench-{}", std::process::id()));

    // (escribiendo, directo, tramos)
    let mut cases: Vec<(bool, bool, usize, Vec<f64>)> = Vec::new();
    for disk in [false, true] {
        for direct in [false, true] {
            cases.extend([1, 2, 4].map(|ways| (disk, direct, ways, Vec::new())));
        }
    }
    let mut failed: Vec<Option<String>> = vec![None; cases.len()];
    for run in 0..runs {
        eprintln!(
            "{}",
            tr!("round {} of {runs}...", "vuelta {} de {runs}...", run + 1)
        );
        // Alternando el orden, para que ningún caso vaya siempre detrás del mismo.
        let mut order: Vec<usize> = (0..cases.len()).collect();
        if run % 2 == 1 {
            order.reverse();
        }
        for i in order {
            if failed[i].is_some() {
                continue;
            }
            let (disk, direct, ways, times) = &mut cases[i];
            let to = disk.then_some(copy.as_path());
            match web::bench(target, cookie, &url, size, *ways, *direct, to).await {
                Ok(took) => times.push(size as f64 / 1e6 / took.as_secs_f64()),
                Err(e) => failed[i] = Some(e.to_string()),
            }
        }
    }

    println!(
        "{}",
        tr!(
            "{file}: {size} bytes, median of {runs} (MB/s, and against 1 part)",
            "{file}: {size} bytes, mediana de {runs} (MB/s, y frente a 1 trozo)"
        )
    );
    let mut one = 0.0;
    for ((disk, direct, ways, mut times), error) in cases.into_iter().zip(failed) {
        let disk = if disk {
            tr!("to disk + check", "a disco + huella")
        } else {
            tr!("network only", "solo red")
        };
        let via = if direct {
            tr!("direct", "directo")
        } else {
            tr!("through hub", "por el hub")
        };
        let label = format!(
            "{disk:<16} {via:<11} {}",
            tr!("parts: {ways}", "trozos: {ways}")
        );
        if ways == 1 {
            one = 0.0;
        }
        match error {
            Some(e) => println!("{label}  -  {e}"),
            None => {
                times.sort_by(f64::total_cmp);
                let n = times.len();
                let median = (times[(n - 1) / 2] + times[n / 2]) / 2.0;
                if ways == 1 {
                    one = median;
                }
                let against = match one > 0.0 {
                    true => format!("{:+.0} %", (median / one - 1.0) * 100.0),
                    false => String::new(),
                };
                println!("{label}  {median:>8.1}  {against}");
            }
        }
    }
    Ok(())
}

/// El destino está apagado: el agente de este equipo los mandará cuando se encienda.
async fn queue_files(
    home: &std::path::Path,
    target: &Target,
    cookie: &str,
    device: &str,
    files: &[PathBuf],
) -> io::Result<()> {
    let mut new = Vec::new();
    for file in files {
        let failed = |e: io::Error| io::Error::new(e.kind(), format!("{}: {e}", file.display()));
        let (source, size) = outbox::Source::file(file).map_err(failed)?;
        let name = file.file_name().and_then(|n| n.to_str()).ok_or_else(|| {
            failed(io::Error::new(
                ErrorKind::InvalidInput,
                tr!("that is not a file", "eso no es un archivo"),
            ))
        })?;
        new.push(outbox::New {
            source,
            name: name.to_owned(),
            size,
        });
    }
    outbox::queue(home, target, cookie, device, new).await?;
    println!(
        "{}",
        tr!(
            "{device} is off: {} file(s) queued, they will be sent when it is on (see `rede outbox`)",
            "{device} está apagado: {} archivo(s) en espera, se mandarán cuando se encienda (ver `rede outbox`)",
            files.len()
        )
    );
    Ok(())
}

fn show_outbox(home: &std::path::Path, cancel: Option<String>) -> io::Result<()> {
    if let Some(id) = cancel {
        run_async(outbox::cancel(home, &id))?;
        println!("{}", tr!("removed from the queue", "quitado de la cola"));
        return Ok(());
    }
    let items = outbox::list(home);
    if items.is_empty() {
        println!("{}", tr!("nothing is waiting", "no hay nada en espera"));
    }
    for item in items {
        let state = match item.state {
            outbox::State::Waiting => tr!("waiting", "en espera"),
            outbox::State::Sending => tr!("sending", "enviando"),
            outbox::State::Failed => tr!("failed", "fallido"),
        };
        println!(
            "{}  {} -> {} ({} bytes)  {state}  {}",
            item.id, item.name, item.device, item.size, item.error
        );
    }
    Ok(())
}

/// Lo mismo que Ajustes > Integración de la app. Los menús llaman a `rede-app`, que va al lado.
fn integrate(target: Option<String>, remove: bool) -> io::Result<()> {
    let user = config::user_home()?;
    let app = std::env::current_exe()?
        .canonicalize()?
        .with_file_name(format!("rede-app{}", std::env::consts::EXE_SUFFIX));
    let Some(id) = target else {
        for d in Desktop::here() {
            let state = if desktop::installed(*d, &user) {
                tr!("installed", "instalado")
            } else {
                "-".into()
            };
            println!("{}\t{state}\t{}", d.id(), d.name());
        }
        if cfg!(target_os = "linux") {
            println!("{}", desktop::thunar(&app));
        }
        return Ok(());
    };
    let which = Desktop::from_id(&id).ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            tr!("unknown target: {id}", "destino desconocido: {id}"),
        )
    })?;
    if remove {
        desktop::uninstall(which, &user)?;
        println!("{}", tr!("removed", "quitado"));
        return Ok(());
    }
    if !app.is_file() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            tr!("{} is not there", "no está {}", app.display()),
        ));
    }
    desktop::install(which, &user, &app)?;
    println!("{}", tr!("installed", "instalado"));
    Ok(())
}

/// Solo lee lo que deja escrito el agente: no abre ningún puerto ni pide contraseña.
fn show_status(home: &std::path::Path, json: bool) -> io::Result<()> {
    let paired = device::paired(home);
    let report: Option<device::Report> = std::fs::read(device::report_file(home))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    // Sin informe no se mira el cerrojo: la carpeta puede no existir todavía.
    let running = report.is_some() && outbox::agent_running(home);
    if json {
        let all = serde_json::json!({ "paired": paired, "running": running, "agent": report });
        println!("{all}");
        return Ok(());
    }
    if !paired {
        println!(
            "{}",
            tr!(
                "not paired with a hub: run `rede join`",
                "sin emparejar con ningún hub: `rede join`"
            )
        );
        return Ok(());
    }
    let Some(r) = report.filter(|_| running) else {
        println!(
            "{}",
            tr!(
                "the agent is not running (or is old): run `rede agent`",
                "el agente no está en marcha (o es antiguo): `rede agent`"
            )
        );
        return Ok(());
    };
    if r.connected {
        println!(
            "{}",
            tr!(
                "connected to the hub at {}",
                "conectado al hub en {}",
                r.hub
            )
        );
    } else {
        println!(
            "{}",
            tr!(
                "the hub at {} is not responding",
                "el hub en {} no responde",
                r.hub
            )
        );
    }
    println!(
        "{}",
        tr!(
            "sharing {} folder(s), {} file(s)",
            "compartiendo {} carpeta(s), {} archivo(s)",
            r.shares,
            r.files
        )
    );
    match (r.inbox, r.free_inbox) {
        (true, Some(free)) => println!(
            "{}",
            tr!(
                "receiving files ({} MiB free)",
                "recibe archivos ({} MiB libres)",
                free >> 20
            )
        ),
        (true, None) => println!("{}", tr!("receiving files", "recibe archivos")),
        (false, _) => println!("{}", tr!("not receiving files", "no recibo archivos")),
    }
    println!(
        "{}",
        tr!("queued sends: {}", "envíos en cola: {}", r.queued)
    );
    let up = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        .saturating_sub(r.started);
    println!(
        "{}",
        tr!(
            "agent {} running for {} h {} min",
            "agente {} en marcha desde hace {} h {} min",
            r.version,
            up / 3600,
            up % 3600 / 60
        )
    );
    Ok(())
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
        Cmd::Outbox { cancel } => return show_outbox(&home, cancel),
        Cmd::Briefcase(cmd) => return briefcase::run(&home, cmd),
        Cmd::Search { words } => return search(&home, &words.join(" ")),
        Cmd::Bench {
            device,
            file,
            runs,
            dir,
        } => return bench(&home, &device, &file, runs, &dir),
        Cmd::Status { json } => return show_status(&home, json),
        Cmd::Integrate { target, remove } => return integrate(target, remove),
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
        Cmd::Index { state } => {
            cfg.set_index(&home, state == "on")?;
            println!(
                "{}",
                if cfg.index {
                    tr!(
                        "indexing what you share: the agent does it in the background",
                        "indexando lo que compartes: lo hace el agente en segundo plano"
                    )
                } else {
                    tr!(
                        "not indexing; the index has been deleted",
                        "no indexo; el índice se ha borrado"
                    )
                }
            );
        }
        Cmd::Inbox { dir, off } => {
            if off || dir.is_some() {
                let old = cfg.set_inbox(&home, &user_home, dir.as_deref())?;
                cfg.save(&home)?;
                if let Some(old) = old {
                    rede_core::incoming::forget_transfers(&old);
                }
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
    // El proceso hijo que abre un documento para indexarlo. Antes que nada: no lee la config.
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|a| a == rede_agent::EXTRACT) {
        let kind = args.next().unwrap_or_default();
        return rede_agent::extract(&kind.to_string_lossy());
    }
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
