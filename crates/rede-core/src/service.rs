//! Arranque automático: los archivos de cada sistema (systemd, launchd, Programador de tareas)
//! y lo poco que hace falta en Windows. Solo llevan rutas y opciones fijas, nunca secretos.

use crate::config;
use crate::tr;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn clean(text: &str) -> io::Result<&str> {
    if text.chars().any(char::is_control) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            tr!(
                "there are control characters in a path or option",
                "hay caracteres de control en una ruta u opción"
            ),
        ));
    }
    Ok(text)
}

fn utf8(path: &Path) -> io::Result<&str> {
    clean(path.to_str().ok_or_else(|| {
        io::Error::new(
            ErrorKind::InvalidInput,
            tr!("the path is not UTF-8", "la ruta no es UTF-8"),
        )
    })?)
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Unidad de usuario de systemd. `%` y `$` tienen significado propio en `ExecStart`.
pub fn systemd_unit(role: &str, exe: &Path, args: &[String]) -> io::Result<String> {
    let quote = |s: &str| {
        format!(
            "\"{}\"",
            s.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%")
                .replace('$', "$$")
        )
    };
    let mut command = quote(utf8(exe)?);
    for arg in args {
        command.push(' ');
        command.push_str(&quote(clean(arg)?));
    }
    Ok(format!(
        "[Unit]\nDescription=Rede {role}\n\n[Service]\nExecStart={command}\nRestart=on-failure\nRestartSec=10\n\n[Install]\nWantedBy=default.target\n"
    ))
}

/// LaunchAgent de macOS (arranca al iniciar sesión y se relanza si falla).
pub fn launchd_plist(label: &str, exe: &Path, args: &[String], log: &Path) -> io::Result<String> {
    let mut items = format!("    <string>{}</string>\n", xml(utf8(exe)?));
    for arg in args {
        items.push_str(&format!("    <string>{}</string>\n", xml(clean(arg)?)));
    }
    let log = xml(utf8(log)?);
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n<dict>\n  <key>Label</key>\n  <string>{label}</string>\n\
  <key>ProgramArguments</key>\n  <array>\n{items}  </array>\n\
  <key>RunAtLoad</key>\n  <true/>\n\
  <key>KeepAlive</key>\n  <dict>\n    <key>SuccessfulExit</key>\n    <false/>\n  </dict>\n\
  <key>ThrottleInterval</key>\n  <integer>10</integer>\n\
  <key>StandardOutPath</key>\n  <string>{log}</string>\n\
  <key>StandardErrorPath</key>\n  <string>{log}</string>\n</dict>\n</plist>\n",
        label = xml(label)
    ))
}

/// Tarea del Programador de Windows: al iniciar sesión, sin privilegios de administrador.
pub fn task_xml(user: &str, exe: &Path, args: &[String]) -> io::Result<String> {
    let mut joined = Vec::new();
    for arg in args {
        let arg = clean(arg)?;
        if arg.contains('"') {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                tr!("an option contains quotes", "una opción lleva comillas"),
            ));
        }
        joined.push(if arg.contains(' ') {
            format!("\"{arg}\"")
        } else {
            arg.to_owned()
        });
    }
    let (user, exe, args) = (xml(clean(user)?), xml(utf8(exe)?), xml(&joined.join(" ")));
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
  <Triggers>\n    <LogonTrigger>\n      <UserId>{user}</UserId>\n    </LogonTrigger>\n  </Triggers>\n\
  <Principals>\n    <Principal id=\"Author\">\n      <UserId>{user}</UserId>\n      <LogonType>InteractiveToken</LogonType>\n      <RunLevel>LeastPrivilege</RunLevel>\n    </Principal>\n  </Principals>\n\
  <Settings>\n    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n    <RestartOnFailure>\n      <Interval>PT1M</Interval>\n      <Count>999</Count>\n    </RestartOnFailure>\n  </Settings>\n\
  <Actions Context=\"Author\">\n    <Exec>\n      <Command>{exe}</Command>\n      <Arguments>{args}</Arguments>\n    </Exec>\n  </Actions>\n</Task>\n"
    ))
}

/// Nombre con el que cada sistema conoce al servicio (`role` es "agent" o "hub").
fn label(role: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("local.rede.{role}")
    } else if cfg!(windows) {
        format!("Rede {role}")
    } else {
        format!("rede-{role}.service")
    }
}

/// El archivo que describe el servicio, y su registro (vacío en Linux: lo lleva journald).
fn files(role: &str) -> io::Result<(PathBuf, PathBuf)> {
    let home = config::user_home()?;
    Ok(if cfg!(target_os = "macos") {
        (
            home.join("Library/LaunchAgents")
                .join(format!("{}.plist", label(role))),
            home.join("Library/Logs").join(format!("rede-{role}.log")),
        )
    } else if cfg!(windows) {
        (
            config::rede_home()?.join(format!("task-{role}.xml")),
            config::rede_home()?.join(format!("{role}.log")),
        )
    } else {
        let base =
            std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
        (base.join("systemd/user").join(label(role)), PathBuf::new())
    })
}

#[cfg(unix)]
fn owner(file: &Path) -> io::Result<u32> {
    use std::os::unix::fs::MetadataExt;
    Ok(fs::metadata(file)?.uid())
}

#[cfg(not(unix))]
fn owner(_: &Path) -> io::Result<u32> {
    Ok(0)
}

fn command(program: &str) -> Command {
    let command = Command::new(program);
    // Sin esto, la app de Windows abriría una consola un instante cada vez que pregunta el estado.
    #[cfg(windows)]
    let command = {
        use std::os::windows::process::CommandExt;
        let mut command = command;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
    };
    command
}

fn run(program: &str, args: &[&str]) -> io::Result<()> {
    let status = command(program).args(args).status().map_err(|e| {
        io::Error::new(
            e.kind(),
            tr!(
                "cannot run {program}: {e}",
                "no puedo ejecutar {program}: {e}"
            ),
        )
    })?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(tr!(
            "`{program} {}` failed ({status})",
            "`{program} {}` falló ({status})",
            args.join(" ")
        )))
    }
}

/// Ejecuta sin enseñar nada: solo interesa si ha ido bien.
fn succeeds(program: &str, args: &[&str]) -> bool {
    command(program)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// ¿Arranca solo al iniciar sesión?
pub fn installed(role: &str) -> bool {
    if cfg!(windows) {
        succeeds("schtasks", &["/Query", "/TN", &label(role)])
    } else {
        files(role).is_ok_and(|(file, _)| file.exists())
    }
}

/// ¿Está en marcha ahora? `None` si no hay forma fiable de saberlo (Windows).
pub fn running(role: &str) -> Option<bool> {
    if cfg!(windows) {
        None
    } else if cfg!(target_os = "macos") {
        let (file, _) = files(role).ok()?;
        let target = owner(&file).map(|uid| format!("gui/{uid}/{}", label(role)));
        Some(target.is_ok_and(|t| succeeds("launchctl", &["print", &t])))
    } else {
        Some(succeeds(
            "systemctl",
            &["--user", "is-active", &label(role)],
        ))
    }
}

fn contents(role: &str, exe: &Path, args: &[String], log: &Path) -> io::Result<String> {
    if cfg!(target_os = "macos") {
        launchd_plist(&label(role), exe, args, log)
    } else if cfg!(windows) {
        let user = format!(
            "{}\\{}",
            std::env::var("USERDOMAIN").unwrap_or_default(),
            std::env::var("USERNAME").unwrap_or_default()
        );
        task_xml(&user, &PathBuf::from(config::display_path(exe)), args)
    } else {
        systemd_unit(role, exe, args)
    }
}

/// Lo que se ha decidido sobre cada papel: `true` encendido, `false` apagado a propósito.
fn choices_file() -> io::Result<PathBuf> {
    Ok(config::rede_home()?.join("autostart.json"))
}

fn read_choices(file: &Path) -> BTreeMap<String, bool> {
    fs::read(file)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// ¿Ya se ha decidido qué hace este equipo?
pub fn chosen(role: &str) -> Option<bool> {
    read_choices(&choices_file().ok()?).get(role).copied()
}

pub fn remember(role: &str, on: bool) -> io::Result<()> {
    let file = choices_file()?;
    config::create_home(&config::rede_home()?)?;
    let mut choices = read_choices(&file);
    choices.insert(role.to_owned(), on);
    config::write_atomic(&file, &serde_json::to_vec(&choices)?)
}

/// Una ruta que mañana no existirá: imagen AppImage, o app de macOS abierta desde Descargas.
fn temporary(exe: &Path) -> bool {
    let text = exe.to_string_lossy();
    text.contains("/AppTranslocation/") || text.starts_with("/tmp/.mount_")
}

/// Un binario recién compilado en `target/`: no se registra solo, para no dejar servicios al desarrollar.
fn developing(exe: &Path) -> bool {
    exe.components().any(|c| c.as_os_str() == "target")
}

/// El archivo del servicio instalado (`None` si no hay, o en Windows, que no lo guardamos).
pub fn unit_text(role: &str) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    fs::read_to_string(files(role).ok()?.0).ok()
}

/// Los valores que un archivo de servicio (systemd o launchd) da a una opción como `--bind`.
pub fn option_values(unit: &str, flag: &str) -> Vec<String> {
    let items: Vec<&str> = if unit.contains("<plist") {
        unit.split("<string>")
            .skip(1)
            .filter_map(|s| s.split("</string>").next())
            .collect()
    } else {
        let line = unit.lines().find_map(|l| l.strip_prefix("ExecStart="));
        line.unwrap_or("").split('"').skip(1).step_by(2).collect()
    };
    items
        .windows(2)
        .filter(|w| w[0] == flag)
        .map(|w| w[1].to_owned())
        .collect()
}

/// Dónde escucha el hub instalado (`None` si no hay servicio o no lo dice).
pub fn hub_bind() -> Option<IpAddr> {
    option_values(&unit_text("hub")?, "--bind")
        .first()?
        .parse()
        .ok()
}

/// Primera ejecución: deja el arranque automático puesto sin que nadie lo pida. Respeta un "apagar"
/// anterior. Con `start`, además lo arranca ya. Devuelve si ha quedado instalado ahora.
pub fn auto_install(role: &str, exe: &Path, args: &[String], start: bool) -> io::Result<bool> {
    // Un servicio que quedó apuntando a `target/` (pruebas) se rehace con el programa instalado.
    let stale = unit_text(role).is_some_and(|t| t.contains("/target/"));
    if developing(exe)
        || temporary(exe)
        || chosen(role) == Some(false)
        || std::env::var_os("REDE_HOME").is_some()
        || (installed(role) && !stale)
    {
        return Ok(false);
    }
    // Al rehacerlo se conserva lo abierto que estuviera el hub.
    let mut args = args.to_vec();
    if let Some(open) = hub_bind().filter(|ip| role == "hub" && !ip.is_loopback()) {
        for a in &mut args {
            if a == "127.0.0.1" {
                *a = open.to_string();
            }
        }
    }
    install(role, exe, &args, false, start)?;
    Ok(true)
}

/// Hace que `exe args` arranque solo, por usuario. Con `print` solo enseña el archivo; sin `start`,
/// empieza en el próximo inicio de sesión.
pub fn install(
    role: &str,
    exe: &Path,
    args: &[String],
    print: bool,
    start: bool,
) -> io::Result<()> {
    if cfg!(windows) && role == "hub" {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            tr!(
                "the hub does not run on Windows",
                "el hub no se ejecuta en Windows"
            ),
        ));
    }
    let (file, log) = files(role)?;
    let label = label(role);
    let text = contents(role, exe, args, &log)?;
    if print {
        println!("# {}\n{text}", file.display());
        return Ok(());
    }
    if std::env::var_os("REDE_HOME").is_some() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            tr!(
                "REDE_HOME is set and the service would not inherit it; unset it (~/.rede will be used)",
                "tienes REDE_HOME definida y el servicio no la heredaría; quítala (se usará ~/.rede)"
            ),
        ));
    }
    if role == "agent" && !config::rede_home()?.join("agent.json").exists() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            tr!(
                "this device is not paired: run `rede join` first",
                "este equipo no está emparejado: primero `rede join`"
            ),
        ));
    }
    if temporary(exe) {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            tr!(
                "this program is in a temporary folder: install it (on macOS, move it to Applications)",
                "este programa está en una carpeta temporal: instálalo (en macOS, muévelo a Aplicaciones)"
            ),
        ));
    }
    if developing(exe) {
        eprintln!(
            "{}",
            tr!(
                "warning: this binary is in `target/`; better install it with `cargo install --path crates/rede`",
                "aviso: este binario está en `target/`; mejor instálalo con `cargo install --path crates/rede`"
            )
        );
    }
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir)?;
    }
    if cfg!(windows) {
        config::create_home(&config::rede_home()?)?;
        // El Programador de tareas quiere UTF-16 con marca de orden de bytes.
        let bytes: Vec<u8> = std::iter::once(0xfeff)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        fs::write(&file, bytes)?;
        let path = file.to_string_lossy().into_owned();
        let created = run("schtasks", &["/Create", "/XML", &path, "/TN", &label, "/F"]);
        let _ = fs::remove_file(&file);
        created?;
        if start {
            run("schtasks", &["/Run", "/TN", &label])?;
        }
        println!(
            "{}",
            tr!("Done. Log: {}", "Listo. Registro: {}", log.display())
        );
    } else if cfg!(target_os = "macos") {
        fs::write(&file, text)?;
        // Sin `start` basta el archivo: launchd lo carga al iniciar sesión.
        if start {
            let domain = format!("gui/{}", owner(&file)?);
            // Si ya estaba cargado, primero se descarga (si no lo estaba, falla y no importa).
            let _ = succeeds("launchctl", &["bootout", &format!("{domain}/{label}")]);
            run(
                "launchctl",
                &["bootstrap", &domain, &file.to_string_lossy()],
            )?;
        }
        println!(
            "{}",
            tr!("Done. Log: {}", "Listo. Registro: {}", log.display())
        );
    } else {
        fs::write(&file, text)?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", &label])?;
        if start {
            // `restart` y no `start`: si ya corría con opciones viejas, que las cambie.
            run("systemctl", &["--user", "restart", &label])?;
        }
        println!(
            "{}",
            tr!(
                "Done. To see what it does: journalctl --user -u {label} -f",
                "Listo. Para ver lo que hace: journalctl --user -u {label} -f"
            )
        );
        println!(
            "{}",
            tr!(
                "To start without anyone logging in (Raspberry): loginctl enable-linger $USER",
                "Para que arranque sin que nadie inicie sesión (la Raspberry): loginctl enable-linger $USER"
            )
        );
    }
    remember(role, true)
}

pub fn uninstall(role: &str) -> io::Result<()> {
    let (file, _) = files(role)?;
    let label = label(role);
    // Primero se apunta: si algo falla después, que no vuelva a instalarse solo.
    remember(role, false)?;
    if !installed(role) {
        return Ok(());
    }
    if cfg!(windows) {
        let _ = succeeds("schtasks", &["/End", "/TN", &label]);
        run("schtasks", &["/Delete", "/TN", &label, "/F"])?;
    } else if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", owner(&file)?);
        let _ = succeeds("launchctl", &["bootout", &format!("{domain}/{label}")]);
        fs::remove_file(&file)?;
    } else {
        run("systemctl", &["--user", "disable", "--now", &label])?;
        fs::remove_file(&file)?;
        run("systemctl", &["--user", "daemon-reload"])?;
    }
    Ok(())
}

/// Windows: suelta la ventana de consola y manda la salida a un archivo. En otros sistemas no hace nada.
pub fn detach_console(log: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        use windows_sys::Win32::System::Console::{
            FreeConsole, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        // Sin rotación fina: si pasa de 1 MiB, el anterior queda como `.old`.
        if std::fs::metadata(log).is_ok_and(|m| m.len() > 1 << 20) {
            let _ = std::fs::rename(log, log.with_extension("log.old"));
        }
        let file = std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(log)?;
        let handle = file.into_raw_handle();
        // SAFETY: el manejador acaba de abrirse, es válido y no se cierra en toda la vida del proceso.
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, handle as _);
            SetStdHandle(STD_ERROR_HANDLE, handle as _);
            FreeConsole();
        }
    }
    let _ = log;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn lee_las_opciones_del_servicio_instalado() {
        let args: Vec<String> = ["hub", "--bind", "192.168.1.7", "--name", "pi.lan"]
            .map(String::from)
            .to_vec();
        let exe = Path::new("/usr/bin/rede");
        for unit in [
            systemd_unit("hub", exe, &args).unwrap(),
            launchd_plist("x", exe, &args, Path::new("/tmp/log")).unwrap(),
        ] {
            assert_eq!(option_values(&unit, "--bind"), ["192.168.1.7"]);
            assert_eq!(option_values(&unit, "--name"), ["pi.lan"]);
            assert!(option_values(&unit, "--port").is_empty());
        }
    }

    #[test]
    fn no_se_registra_solo_lo_pasajero_ni_lo_de_desarrollo() {
        assert!(temporary(Path::new("/tmp/.mount_RedeAb/usr/bin/rede-app")));
        assert!(temporary(Path::new(
            "/private/var/folders/x/AppTranslocation/y/d/Rede.app/rede-app"
        )));
        assert!(!temporary(Path::new("/usr/bin/rede-app")));
        assert!(developing(Path::new("/home/a/Rede/target/release/rede")));
        assert!(!developing(Path::new("/home/a/.cargo/bin/rede")));
    }

    #[test]
    fn systemd_cita_espacios_y_signos() {
        let unit = systemd_unit(
            "hub",
            Path::new("/home/a b/%x/rede"),
            &args(&["hub", "--name", "p$i\"q"]),
        )
        .unwrap();
        assert!(
            unit.contains("ExecStart=\"/home/a b/%%x/rede\" \"hub\" \"--name\" \"p$$i\\\"q\""),
            "{unit}"
        );
        assert!(unit.contains("Restart=on-failure"));
        assert!(
            systemd_unit("agent", Path::new("/a\nExecStartPre=/bin/x"), &[]).is_err(),
            "no se inyectan líneas"
        );
    }

    #[test]
    fn plist_y_tarea_escapan_xml() {
        let exe = Path::new("/Users/a&b/<rede>");
        let plist = launchd_plist(
            "local.rede.agent",
            exe,
            &args(&["agent"]),
            Path::new("/tmp/x.log"),
        )
        .unwrap();
        assert!(plist.contains("/Users/a&amp;b/&lt;rede&gt;"), "{plist}");
        assert!(plist.contains("<string>agent</string>"));
        let task = task_xml(
            "PC\\Ana",
            Path::new("C:\\Archivos de programa\\rede.exe"),
            &args(&["agent", "--background"]),
        )
        .unwrap();
        assert!(
            task.contains("<Arguments>agent --background</Arguments>"),
            "{task}"
        );
        assert!(task.contains("<UserId>PC\\Ana</UserId>") && task.contains("LeastPrivilege"));
        assert!(task_xml("u", exe, &args(&["x\"y"])).is_err());
    }
}
