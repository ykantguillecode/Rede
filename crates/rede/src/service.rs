//! `rede install-service` / `uninstall-service`: que el agente o el hub arranquen solos.
//! Siempre por usuario: el agente necesita tus carpetas y tu `~/.rede`.

use rede_core::config;
use rede_core::service::{launchd_plist, systemd_unit, task_xml};
use std::fs;
use std::io::{self, ErrorKind};
use std::net::IpAddr;
use std::path::PathBuf;
use std::process::Command;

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

fn run(program: &str, args: &[&str]) -> io::Result<()> {
    let status = Command::new(program)
        .args(args)
        .status()
        .map_err(|e| io::Error::new(e.kind(), format!("no puedo ejecutar {program}: {e}")))?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "`{program} {}` falló ({status})",
            args.join(" ")
        )))
    }
}

struct Paths {
    /// El archivo que describe el servicio.
    file: PathBuf,
    log: PathBuf,
    label: String,
}

fn paths(role: Role) -> io::Result<Paths> {
    let home = config::user_home()?;
    let name = role.name();
    Ok(if cfg!(target_os = "macos") {
        let label = format!("local.rede.{name}");
        Paths {
            file: home
                .join("Library/LaunchAgents")
                .join(format!("{label}.plist")),
            log: home.join("Library/Logs").join(format!("rede-{name}.log")),
            label,
        }
    } else if cfg!(windows) {
        Paths {
            file: config::rede_home()?.join(format!("task-{name}.xml")),
            log: config::rede_home()?.join(format!("{name}.log")),
            label: format!("Rede {name}"),
        }
    } else {
        let base =
            std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
        Paths {
            file: base
                .join("systemd/user")
                .join(format!("rede-{name}.service")),
            log: PathBuf::new(),
            label: format!("rede-{name}.service"),
        }
    })
}

#[cfg(unix)]
fn owner(file: &std::path::Path) -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata(file)?.uid())
}

#[cfg(not(unix))]
fn owner(_: &std::path::Path) -> io::Result<u32> {
    Ok(0)
}

fn contents(role: Role, hub: &HubArgs, p: &Paths) -> io::Result<String> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let args = arguments(role, hub);
    if cfg!(target_os = "macos") {
        launchd_plist(&p.label, &exe, &args, &p.log)
    } else if cfg!(windows) {
        let user = format!(
            "{}\\{}",
            std::env::var("USERDOMAIN").unwrap_or_default(),
            std::env::var("USERNAME").unwrap_or_default()
        );
        let exe = PathBuf::from(config::display_path(&exe));
        task_xml(&user, &exe, &args)
    } else {
        systemd_unit(role.name(), &exe, &args)
    }
}

pub fn install(role: Role, hub: HubArgs, print: bool) -> io::Result<()> {
    if cfg!(windows) && role == Role::Hub {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "el hub no se ejecuta en Windows",
        ));
    }
    let p = paths(role)?;
    let text = contents(role, &hub, &p)?;
    if print {
        println!("# {}\n{text}", p.file.display());
        return Ok(());
    }
    if std::env::var_os("REDE_HOME").is_some() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "tienes REDE_HOME definida y el servicio no la heredaría; quítala (se usará ~/.rede)",
        ));
    }
    if role == Role::Agent && !config::rede_home()?.join("agent.json").exists() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "este equipo no está emparejado: primero `rede join`",
        ));
    }
    if std::env::current_exe()?
        .components()
        .any(|c| c.as_os_str() == "target")
    {
        eprintln!(
            "aviso: este binario está en `target/`; mejor instálalo con `cargo install --path crates/rede`"
        );
    }
    if let Some(dir) = p.file.parent() {
        fs::create_dir_all(dir)?;
    }
    if cfg!(windows) {
        config::create_home(&config::rede_home()?)?;
        // El Programador de tareas quiere UTF-16 con marca de orden de bytes.
        let bytes: Vec<u8> = std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        fs::write(&p.file, bytes)?;
        let file = p.file.to_string_lossy().into_owned();
        let created = run(
            "schtasks",
            &["/Create", "/XML", &file, "/TN", &p.label, "/F"],
        );
        let _ = fs::remove_file(&p.file);
        created?;
        run("schtasks", &["/Run", "/TN", &p.label])?;
        println!("Listo. Registro: {}", p.log.display());
    } else if cfg!(target_os = "macos") {
        fs::write(&p.file, text)?;
        let domain = format!("gui/{}", owner(&p.file)?);
        // Si ya estaba cargado, primero se descarga (si no lo estaba, falla y no importa).
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("{domain}/{}", p.label)])
            .status();
        run(
            "launchctl",
            &["bootstrap", &domain, &p.file.to_string_lossy()],
        )?;
        println!("Listo. Registro: {}", p.log.display());
    } else {
        fs::write(&p.file, text)?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", &p.label])?;
        // `restart` y no `start`: si ya corría con opciones viejas, que las cambie.
        run("systemctl", &["--user", "restart", &p.label])?;
        println!(
            "Listo. Para ver lo que hace: journalctl --user -u {} -f",
            p.label
        );
        println!(
            "Para que arranque sin que nadie inicie sesión (la Raspberry): loginctl enable-linger $USER"
        );
    }
    Ok(())
}

pub fn uninstall(role: Role) -> io::Result<()> {
    let p = paths(role)?;
    if cfg!(windows) {
        let _ = Command::new("schtasks")
            .args(["/End", "/TN", &p.label])
            .status();
        run("schtasks", &["/Delete", "/TN", &p.label, "/F"])?;
    } else if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", owner(&p.file)?);
        let _ = Command::new("launchctl")
            .args(["bootout", &format!("{domain}/{}", p.label)])
            .status();
        fs::remove_file(&p.file)?;
    } else {
        run("systemctl", &["--user", "disable", "--now", &p.label])?;
        fs::remove_file(&p.file)?;
        run("systemctl", &["--user", "daemon-reload"])?;
    }
    println!("{} ya no arranca solo.", role.name());
    Ok(())
}
