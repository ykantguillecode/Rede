//! Arranque automático: los archivos de cada sistema (systemd, launchd, Programador de tareas)
//! y lo poco que hace falta en Windows. Solo llevan rutas y opciones fijas, nunca secretos.

use std::io::{self, ErrorKind};
use std::path::Path;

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
