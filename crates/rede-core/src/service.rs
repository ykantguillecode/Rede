//! Arranque automático: los archivos de cada sistema (systemd, launchd, Programador de tareas)
//! y lo poco que hace falta en Windows. Solo llevan rutas y opciones fijas, nunca secretos.

use crate::config;
use crate::device;
use crate::tr;
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, ErrorKind};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// El puerto del hub si nadie dice otro.
pub const PORT: u16 = 7070;

/// Los dos servicios que Rede puede dejar en marcha.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Role {
    Agent,
    Hub,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Agent => "agent",
            Role::Hub => "hub",
        }
    }
}

/// Cómo se arranca el hub. La CLI, la app y el archivo del servicio dicen lo mismo con esto.
#[derive(Clone, PartialEq, Debug)]
pub struct HubArgs {
    pub port: u16,
    pub bind: IpAddr,
    pub names: Vec<String>,
    pub no_mdns: bool,
}

impl Default for HubArgs {
    fn default() -> Self {
        HubArgs {
            port: PORT,
            bind: IpAddr::from([127, 0, 0, 1]),
            names: Vec::new(),
            no_mdns: false,
        }
    }
}

impl HubArgs {
    pub fn to_args(&self) -> Vec<String> {
        let mut args: Vec<String> = [
            "hub",
            "--port",
            &self.port.to_string(),
            "--bind",
            &self.bind.to_string(),
        ]
        .map(String::from)
        .to_vec();
        if self.no_mdns {
            args.push("--no-mdns".into());
        }
        for name in &self.names {
            args.extend(["--name".into(), name.clone()]);
        }
        args
    }

    /// Lee las opciones en cualquier orden; lo que falte o no se entienda queda por defecto.
    pub fn from_args(args: &[String]) -> Self {
        let mut hub = HubArgs::default();
        for (i, flag) in args.iter().enumerate() {
            let value = args.get(i + 1);
            match flag.as_str() {
                "--port" => hub.port = value.and_then(|v| v.parse().ok()).unwrap_or(hub.port),
                "--bind" => hub.bind = value.and_then(|v| v.parse().ok()).unwrap_or(hub.bind),
                "--name" => hub.names.extend(value.cloned()),
                "--no-mdns" => hub.no_mdns = true,
                _ => {}
            }
        }
        hub
    }
}

pub fn agent_args() -> Vec<String> {
    let mut args = vec![Role::Agent.name().to_owned()];
    // En Windows, sin ventana de consola.
    if cfg!(windows) {
        args.push("--background".into());
    }
    args
}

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
fn label(role: Role) -> String {
    let role = role.name();
    if cfg!(target_os = "macos") {
        format!("local.rede.{role}")
    } else if cfg!(windows) {
        format!("Rede {role}")
    } else {
        format!("rede-{role}.service")
    }
}

/// El archivo que describe el servicio, y su registro (vacío en Linux: lo lleva journald).
fn files(role: Role) -> io::Result<(PathBuf, PathBuf)> {
    let home = config::user_home()?;
    Ok(if cfg!(target_os = "macos") {
        (
            home.join("Library/LaunchAgents")
                .join(format!("{}.plist", label(role))),
            home.join("Library/Logs")
                .join(format!("rede-{}.log", role.name())),
        )
    } else if cfg!(windows) {
        (
            config::rede_home()?.join(format!("task-{}.xml", role.name())),
            config::rede_home()?.join(format!("{}.log", role.name())),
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
pub fn installed(role: Role) -> bool {
    if cfg!(windows) {
        succeeds("schtasks", &["/Query", "/TN", &label(role)])
    } else {
        files(role).is_ok_and(|(file, _)| file.exists())
    }
}

/// ¿Está en marcha ahora? `None` si no hay forma fiable de saberlo (Windows).
pub fn running(role: Role) -> Option<bool> {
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

fn contents(role: Role, exe: &Path, args: &[String], log: &Path) -> io::Result<String> {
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
        systemd_unit(role.name(), exe, args)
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
pub fn chosen(role: Role) -> Option<bool> {
    read_choices(&choices_file().ok()?)
        .get(role.name())
        .copied()
}

pub fn remember(role: Role, on: bool) -> io::Result<()> {
    let file = choices_file()?;
    config::create_home(&config::rede_home()?)?;
    let mut choices = read_choices(&file);
    choices.insert(role.name().to_owned(), on);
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
fn unit_text(role: Role) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    fs::read_to_string(files(role).ok()?.0).ok()
}

/// El programa y las opciones que arranca un archivo de servicio (systemd o launchd), deshaciendo
/// lo que escapan `systemd_unit` y `launchd_plist`.
fn unit_args(unit: &str) -> Vec<String> {
    if unit.contains("<plist") {
        // Solo la lista de argumentos: el plist lleva más textos (etiqueta, registro).
        let list = unit
            .split("<key>ProgramArguments</key>")
            .nth(1)
            .unwrap_or("");
        let list = list.split("</array>").next().unwrap_or("");
        return list
            .split("<string>")
            .skip(1)
            .filter_map(|s| s.split("</string>").next())
            .map(unxml)
            .collect();
    }
    let line = unit.lines().find_map(|l| l.strip_prefix("ExecStart="));
    let mut args = Vec::new();
    let mut chars = line.unwrap_or("").chars();
    while chars.any(|c| c == '"') {
        let mut arg = String::new();
        while let Some(c) = chars.next() {
            match c {
                '"' => break,
                '\\' => arg.extend(chars.next()),
                c => arg.push(c),
            }
        }
        args.push(arg.replace("%%", "%").replace("$$", "$"));
    }
    args
}

fn unxml(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// Lo que dice el hub instalado (`None` si no hay servicio, o en Windows).
pub fn installed_hub() -> Option<HubArgs> {
    Some(HubArgs::from_args(&unit_args(&unit_text(Role::Hub)?)))
}

/// Primera ejecución: deja el arranque automático puesto sin que nadie lo pida. Respeta un "apagar"
/// anterior. Con `start`, además lo arranca ya. Devuelve si ha quedado instalado ahora.
pub fn auto_install(role: Role, exe: &Path, args: &[String], start: bool) -> io::Result<bool> {
    // Un servicio que quedó apuntando a `target/` (pruebas) se rehace con el programa instalado.
    let stale = unit_text(role)
        .and_then(|t| unit_args(&t).into_iter().next())
        .is_some_and(|program| developing(Path::new(&program)));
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
    if role == Role::Hub
        && let Some(old) = installed_hub().filter(|h| !h.bind.is_loopback())
    {
        let mut hub = HubArgs::from_args(&args);
        if hub.bind.is_loopback() {
            hub.bind = old.bind;
            args = hub.to_args();
        }
    }
    install(role, exe, &args, false, start)?;
    Ok(true)
}

/// Hace que `exe args` arranque solo, por usuario. Con `print` solo enseña el archivo; sin `start`,
/// empieza en el próximo inicio de sesión.
pub fn install(
    role: Role,
    exe: &Path,
    args: &[String],
    print: bool,
    start: bool,
) -> io::Result<()> {
    if cfg!(windows) && role == Role::Hub {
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
    if role == Role::Agent && !device::paired(&config::rede_home()?) {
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

pub fn uninstall(role: Role) -> io::Result<()> {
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

/// El agente sin ventana (Windows): la salida va a `agent.log`.
pub fn background_log() -> io::Result<()> {
    let home = config::rede_home()?;
    config::create_home(&home)?;
    detach_console(&home.join("agent.log"))
}

/// Windows: suelta la ventana de consola y manda la salida a un archivo. En otros sistemas no hace nada.
fn detach_console(log: &Path) -> io::Result<()> {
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
    fn las_opciones_del_hub_sobreviven_al_archivo_del_servicio() {
        let hub = HubArgs {
            port: 8443,
            bind: "192.168.1.7".parse().unwrap(),
            names: vec!["pi.lan".into(), r#"a b$%"q\&<'&amp;"#.into()],
            no_mdns: true,
        };
        let exe = Path::new("/usr/bin/rede");
        // Las opciones se escriben como las escribía la CLI: un servicio ya instalado no cambia.
        let odd = hub.names[1].as_str();
        assert_eq!(
            hub.to_args(),
            args(&[
                "hub",
                "--port",
                "8443",
                "--bind",
                "192.168.1.7",
                "--no-mdns",
                "--name",
                "pi.lan",
                "--name",
                odd
            ])
        );
        // La app las escribía en otro orden: esos archivos se tienen que seguir leyendo.
        let old_app = args(&[
            "hub",
            "--bind",
            "192.168.1.7",
            "--name",
            "pi.lan",
            "--name",
            odd,
            "--port",
            "8443",
            "--no-mdns",
        ]);
        for options in [hub.to_args(), old_app] {
            for unit in [
                systemd_unit("hub", exe, &options).unwrap(),
                launchd_plist("x", exe, &options, Path::new("/tmp/log")).unwrap(),
            ] {
                assert_eq!(HubArgs::from_args(&unit_args(&unit)), hub, "{unit}");
                assert_eq!(unit_args(&unit)[0], "/usr/bin/rede");
            }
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
