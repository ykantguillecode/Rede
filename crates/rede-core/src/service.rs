//! Arranque automático: los archivos de cada sistema (systemd, launchd, Programador de tareas)
//! y lo poco que hace falta en Windows. Solo llevan rutas y opciones fijas, nunca secretos.

use crate::config;
use std::fs;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn clean(text: &str) -> io::Result<&str> {
    if text.chars().any(char::is_control) {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "hay caracteres de control en una ruta u opción",
        ));
    }
    Ok(text)
}

fn utf8(path: &Path) -> io::Result<&str> {
    clean(
        path.to_str()
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "la ruta no es UTF-8"))?,
    )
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
                "una opción lleva comillas",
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
    let status = command(program)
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

/// Hace que `exe args` arranque solo, por usuario. Con `print` solo enseña el archivo.
pub fn install(role: &str, exe: &Path, args: &[String], print: bool) -> io::Result<()> {
    if cfg!(windows) && role == "hub" {
        return Err(io::Error::new(
            ErrorKind::Unsupported,
            "el hub no se ejecuta en Windows",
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
            "tienes REDE_HOME definida y el servicio no la heredaría; quítala (se usará ~/.rede)",
        ));
    }
    if role == "agent" && !config::rede_home()?.join("agent.json").exists() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            "este equipo no está emparejado: primero `rede join`",
        ));
    }
    if exe.components().any(|c| c.as_os_str() == "target") {
        eprintln!(
            "aviso: este binario está en `target/`; mejor instálalo con `cargo install --path crates/rede`"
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
        run("schtasks", &["/Run", "/TN", &label])?;
        println!("Listo. Registro: {}", log.display());
    } else if cfg!(target_os = "macos") {
        fs::write(&file, text)?;
        let domain = format!("gui/{}", owner(&file)?);
        // Si ya estaba cargado, primero se descarga (si no lo estaba, falla y no importa).
        let _ = succeeds("launchctl", &["bootout", &format!("{domain}/{label}")]);
        run(
            "launchctl",
            &["bootstrap", &domain, &file.to_string_lossy()],
        )?;
        println!("Listo. Registro: {}", log.display());
    } else {
        fs::write(&file, text)?;
        run("systemctl", &["--user", "daemon-reload"])?;
        run("systemctl", &["--user", "enable", &label])?;
        // `restart` y no `start`: si ya corría con opciones viejas, que las cambie.
        run("systemctl", &["--user", "restart", &label])?;
        println!("Listo. Para ver lo que hace: journalctl --user -u {label} -f");
        println!(
            "Para que arranque sin que nadie inicie sesión (la Raspberry): loginctl enable-linger $USER"
        );
    }
    Ok(())
}

pub fn uninstall(role: &str) -> io::Result<()> {
    let (file, _) = files(role)?;
    let label = label(role);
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
