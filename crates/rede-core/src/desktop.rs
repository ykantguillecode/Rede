//! Integración con el escritorio: «Enviar con Rede» y «Compartir en Rede» en el menú contextual.
//! Solo escribe archivos propios bajo la carpeta del usuario (en Windows, claves de `HKCU`); lo
//! que llaman es `rede-app send|share -- <rutas>`, que siempre confirma en la ventana.

use crate::tr;
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Desktop {
    Kde,
    Plasmoid,
    Nautilus,
    Nemo,
    Explorer,
    Finder,
}

use Desktop::*;

impl Desktop {
    /// Los de este sistema.
    pub fn here() -> &'static [Desktop] {
        if cfg!(windows) {
            &[Explorer]
        } else if cfg!(target_os = "macos") {
            &[Finder]
        } else {
            &[Kde, Plasmoid, Nautilus, Nemo]
        }
    }

    pub fn id(self) -> &'static str {
        match self {
            Kde => "kde",
            Plasmoid => "plasmoid",
            Nautilus => "nautilus",
            Nemo => "nemo",
            Explorer => "explorer",
            Finder => "finder",
        }
    }

    pub fn from_id(id: &str) -> Option<Desktop> {
        Desktop::here().iter().copied().find(|d| d.id() == id)
    }

    pub fn name(self) -> String {
        match self {
            Kde => tr!("Dolphin menu (KDE)", "Menú de Dolphin (KDE)"),
            Plasmoid => tr!("Plasma widget (KDE)", "Widget de Plasma (KDE)"),
            Nautilus => tr!(
                "Files menu (GNOME, needs python3-nautilus)",
                "Menú de Archivos (GNOME, necesita python3-nautilus)"
            ),
            Nemo => tr!("Nemo menu (Cinnamon)", "Menú de Nemo (Cinnamon)"),
            Explorer => tr!(
                "Explorer menu and “Send to”",
                "Menú del Explorador y «Enviar a»"
            ),
            Finder => tr!("Finder quick actions", "Acciones rápidas del Finder"),
        }
    }
}

/// Thunar guarda sus acciones en un XML que es del usuario: no se toca, se explica.
pub fn thunar(exe: &Path) -> String {
    let exe = exe.display();
    tr!(
        "Thunar: Edit > Configure custom actions, command \"{exe}\" send -- %F (and share -- %F for folders only).",
        "Thunar: Editar > Configurar acciones personalizadas, orden \"{exe}\" send -- %F (y share -- %F solo para carpetas)."
    )
}

/// Los dos menús: (orden, texto en inglés, en español, ¿solo carpetas?).
const VERBS: [(&str, &str, &str, bool); 2] = [
    ("send", "Send with Rede", "Enviar con Rede", false),
    ("share", "Share in Rede", "Compartir en Rede", true),
];

/// Un argumento de `Exec=`: las comillas de la especificación y el escapado de los valores.
/// Vale también para Nemo, que lo parte como una shell pero no lo ejecuta en ninguna.
fn exec_quote(text: &str) -> String {
    let mut quoted = String::from("\"");
    for c in text.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted.replace('\\', "\\\\").replace('%', "%%")
}

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Lo que ejecuta la Acción rápida: las rutas llegan como argumentos, nunca dentro del texto.
fn mac_script(exe: &str, verb: &str) -> String {
    format!("{} {verb} -- \"$@\" >/dev/null 2>&1 &", sh_quote(exe))
}

fn workflow(exe: &str, verb: &str, title: &str, folders: bool) -> [(String, String); 2] {
    let dir = format!("Library/Services/rede-{verb}.workflow/Contents");
    let kind = if folders {
        "public.folder"
    } else {
        "public.item"
    };
    let plist = |body: String| {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n{body}</dict></plist>\n"
        )
    };
    let info = plist(format!(
        "<key>NSServices</key><array><dict>\n\
         <key>NSMenuItem</key><dict><key>default</key><string>{}</string></dict>\n\
         <key>NSMessage</key><string>runWorkflowAsService</string>\n\
         <key>NSSendFileTypes</key><array><string>{kind}</string></array>\n\
         </dict></array>\n",
        xml(title)
    ));
    let flow = plist(format!(
        "<key>AMDocumentVersion</key><string>2</string>\n\
         <key>actions</key><array><dict><key>action</key><dict>\n\
         <key>ActionBundlePath</key><string>/System/Library/Automator/Run Shell Script.action</string>\n\
         <key>ActionName</key><string>Run Shell Script</string>\n\
         <key>ActionParameters</key><dict>\n\
         <key>COMMAND_STRING</key><string>{}</string>\n\
         <key>inputMethod</key><integer>1</integer>\n\
         <key>shell</key><string>/bin/sh</string></dict>\n\
         <key>BundleIdentifier</key><string>com.apple.RunShellScript</string>\n\
         <key>Class Name</key><string>RunShellScriptAction</string>\n\
         </dict></dict></array>\n\
         <key>connectors</key><dict/>\n\
         <key>workflowMetaData</key><dict>\n\
         <key>serviceInputTypeIdentifier</key><string>com.apple.Automator.fileSystemObject</string>\n\
         <key>workflowTypeIdentifier</key><string>com.apple.Automator.servicesMenu</string>\n\
         </dict>\n",
        xml(&mac_script(exe, verb))
    ));
    [
        (format!("{dir}/Info.plist"), info),
        (format!("{dir}/document.wflow"), flow),
    ]
}

const NAUTILUS: &str = r#"# Rede: "Send with Rede" / "Share in Rede". Installed by Rede; removed from its settings.
import subprocess

from gi.repository import GObject, Nautilus

APP = @APP@
LABELS = @LABELS@


class RedeMenu(GObject.GObject, Nautilus.MenuProvider):
    def get_file_items(self, *args):
        files = args[-1]
        paths = [f.get_location().get_path() for f in files]
        if not paths or None in paths:
            return []
        verbs = ["send"]
        if all(f.is_directory() for f in files):
            verbs.append("share")
        return [self._item(verb, paths) for verb in verbs]

    def _item(self, verb, paths):
        item = Nautilus.MenuItem(name="Rede::" + verb, label=LABELS[verb])
        item.connect("activate", lambda *_: subprocess.Popen(
            [APP, verb, "--", *paths], start_new_session=True))
        return item
"#;

const PLASMOID_META: &str = r#"{
  "KPlugin": {
    "Id": "local.rede.plasmoid",
    "Name": "Rede",
    "Description": "Rede agent status",
    "Description[es]": "Estado del agente de Rede",
    "Icon": "rede-app",
    "Category": "System Information"
  },
  "KPackageStructure": "Plasma/Applet",
  "X-Plasma-API-Minimum-Version": "6.0"
}
"#;

const PLASMOID_QML: &str = r#"// Rede: reads `rede status --json` every few seconds. Installed by Rede.
import QtQuick
import QtQuick.Layouts
import org.kde.plasma.plasmoid
import org.kde.plasma.components as PlasmaComponents
import org.kde.plasma.plasma5support as Plasma5Support

PlasmoidItem {
    id: root
    property var status: null
    // Constant commands: nothing from files or the network ever reaches the shell.
    readonly property string statusCommand: @STATUS@
    readonly property string openCommand: @OPEN@
    readonly property var texts: @TEXTS@

    function line() {
        if (!status) return texts.unknown
        if (!status.paired) return texts.unpaired
        if (!status.running || !status.agent) return texts.stopped
        return status.agent.connected ? texts.connected : texts.offline
    }

    Plasma5Support.DataSource {
        id: shell
        engine: "executable"
        connectedSources: [root.statusCommand]
        interval: 5000
        onNewData: (source, data) => {
            if (source === root.statusCommand) {
                try { root.status = JSON.parse(data.stdout) } catch (e) { root.status = null }
            } else {
                disconnectSource(source)
            }
        }
    }

    toolTipSubText: line()

    fullRepresentation: ColumnLayout {
        Layout.minimumWidth: 220
        PlasmaComponents.Label { text: "Rede"; font.bold: true }
        PlasmaComponents.Label { text: root.line(); textFormat: Text.PlainText }
        PlasmaComponents.Label {
            visible: root.status !== null && root.status.running && root.status.agent !== null
            textFormat: Text.PlainText
            text: visible ? root.texts.shares + ": " + root.status.agent.shares
                + " · " + root.texts.queued + ": " + root.status.agent.queued : ""
        }
        PlasmaComponents.Button {
            text: root.texts.open
            onClicked: shell.connectSource(root.openCommand)
        }
    }
}
"#;

/// Los archivos de cada integración: (ruta bajo la carpeta del usuario, contenido, ¿ejecutable?).
fn files(desktop: Desktop, exe: &str) -> Vec<(String, String, bool)> {
    let label = |en: &str, es: &str| tr!("{en}", "{es}");
    let json = |v: serde_json::Value| v.to_string();
    match desktop {
        // Plasma 6 solo hace caso a un `.desktop` de menú si es ejecutable.
        Kde => VERBS
            .iter()
            .map(|(verb, en, es, folders)| {
                let mime = if *folders {
                    "inode/directory;"
                } else {
                    "all/all;"
                };
                let text = format!(
                    "[Desktop Entry]\nType=Service\nMimeType={mime}\nActions={verb};\n\
                     X-KDE-Priority=TopLevel\n\n[Desktop Action {verb}]\nName={en}\nName[es]={es}\n\
                     Icon=rede-app\nExec={} {verb} -- %F\n",
                    exec_quote(exe)
                );
                let path = format!(".local/share/kio/servicemenus/rede-{verb}.desktop");
                (path, text, true)
            })
            .collect(),
        // `%U` y comillas dobles: en una URI no queda nada que las rompa.
        Nemo => VERBS
            .iter()
            .map(|(verb, en, es, folders)| {
                let what = if *folders { "dir;" } else { "any;" };
                let text = format!(
                    "[Nemo Action]\nName={en}\nName[es]={es}\nIcon-Name=rede-app\n\
                     Exec={} {verb} -- %U\nQuote=double\nSelection=notnone\nExtensions={what}\n",
                    exec_quote(exe)
                );
                let path = format!(".local/share/nemo/actions/rede-{verb}.nemo_action");
                (path, text, false)
            })
            .collect(),
        Nautilus => {
            let labels: serde_json::Map<_, _> = VERBS
                .iter()
                .map(|(verb, en, es, _)| ((*verb).to_owned(), label(en, es).into()))
                .collect();
            // Una cadena JSON es también un literal de Python.
            let text = NAUTILUS
                .replace("@LABELS@", &json(labels.into()))
                .replace("@APP@", &json(exe.into()));
            let path = ".local/share/nautilus-python/extensions/rede.py".into();
            vec![(path, text, false)]
        }
        Plasmoid => {
            let app = Path::new(exe);
            let cli = app.with_file_name("rede").display().to_string();
            let texts = serde_json::json!({
                "unknown": tr!("no data", "sin datos"),
                "unpaired": tr!("not paired with a hub", "sin emparejar con ningún hub"),
                "stopped": tr!("the agent is not running", "el agente no está en marcha"),
                "connected": tr!("connected to the hub", "conectado al hub"),
                "offline": tr!("cannot reach the hub", "no llega al hub"),
                "shares": tr!("shared folders", "carpetas compartidas"),
                "queued": tr!("waiting to be sent", "en espera de envío"),
                "open": tr!("Open Rede", "Abrir Rede"),
            });
            let qml = PLASMOID_QML
                .replace("@TEXTS@", &json(texts))
                .replace(
                    "@STATUS@",
                    &json(format!("{} status --json", sh_quote(&cli)).into()),
                )
                // Suelta: si no, la orden no acaba hasta que se cierra la app y se repite cada 5 s.
                .replace(
                    "@OPEN@",
                    &json(format!("{} >/dev/null 2>&1 &", sh_quote(exe)).into()),
                );
            let dir = ".local/share/plasma/plasmoids/local.rede.plasmoid";
            vec![
                (format!("{dir}/metadata.json"), PLASMOID_META.into(), false),
                (format!("{dir}/contents/ui/main.qml"), qml, false),
            ]
        }
        Finder => VERBS
            .iter()
            .flat_map(|(verb, en, es, folders)| workflow(exe, verb, &label(en, es), *folders))
            .map(|(path, text)| (path, text, false))
            .collect(),
        Explorer => Vec::new(),
    }
}

fn text_of(exe: &Path) -> io::Result<&str> {
    exe.to_str()
        .filter(|t| !t.chars().any(char::is_control))
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidInput,
                tr!(
                    "the program's path cannot go in a menu",
                    "la ruta del programa no se puede poner en un menú"
                ),
            )
        })
}

/// `exe` es `rede-app`. Instalar encima actualiza.
pub fn install(desktop: Desktop, user_home: &Path, exe: &Path) -> io::Result<()> {
    // En Linux, tras actualizarse con Rede abierta, la ruta propia acaba en « (deleted)».
    if !exe.is_file() {
        return Err(io::Error::new(
            ErrorKind::NotFound,
            tr!(
                "the program is no longer where it was: restart Rede and try again",
                "el programa ya no está donde estaba: reinicia Rede y vuelve a intentarlo"
            ),
        ));
    }
    write(desktop, user_home, exe)
}

fn write(desktop: Desktop, user_home: &Path, exe: &Path) -> io::Result<()> {
    let exe = text_of(exe)?;
    if desktop == Explorer {
        return explorer::install(exe);
    }
    for (path, text, executable) in files(desktop, exe) {
        let path = user_home.join(path);
        std::fs::create_dir_all(path.parent().unwrap_or(user_home))?;
        std::fs::write(&path, text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = if executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = executable;
    }
    Ok(())
}

/// Lo que es solo nuestro y se borra entero.
fn owned(desktop: Desktop, user_home: &Path) -> Vec<PathBuf> {
    let all = |names: &[&str]| names.iter().map(|n| user_home.join(n)).collect();
    match desktop {
        Plasmoid => all(&[".local/share/plasma/plasmoids/local.rede.plasmoid"]),
        Finder => all(&[
            "Library/Services/rede-send.workflow",
            "Library/Services/rede-share.workflow",
        ]),
        _ => files(desktop, "rede-app")
            .into_iter()
            .map(|(path, ..)| user_home.join(path))
            .collect(),
    }
}

pub fn installed(desktop: Desktop, user_home: &Path) -> bool {
    if desktop == Explorer {
        return explorer::installed();
    }
    owned(desktop, user_home).iter().any(|p| p.exists())
}

pub fn uninstall(desktop: Desktop, user_home: &Path) -> io::Result<()> {
    if desktop == Explorer {
        return explorer::uninstall();
    }
    for path in owned(desktop, user_home) {
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        match removed {
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

#[cfg(windows)]
mod explorer {
    use super::VERBS;
    use crate::tr;
    use std::io;
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Command;

    const NO_WINDOW: u32 = 0x0800_0000;

    /// (clave, orden): los archivos y las carpetas son clases distintas.
    const KEYS: [(&str, &str); 3] = [
        (r"HKCU\Software\Classes\*\shell\RedeSend", "send"),
        (r"HKCU\Software\Classes\Directory\shell\RedeSend", "send"),
        (r"HKCU\Software\Classes\Directory\shell\RedeShare", "share"),
    ];

    fn run(program: &str, args: &[&str], env: &[(&str, &str)]) -> io::Result<()> {
        let out = Command::new(program)
            .args(args)
            .envs(env.iter().copied())
            .creation_flags(NO_WINDOW)
            .output()?;
        if out.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ))
        }
    }

    fn send_to() -> io::Result<PathBuf> {
        let appdata = std::env::var_os("APPDATA").ok_or(io::ErrorKind::NotFound)?;
        Ok(PathBuf::from(appdata).join(r"Microsoft\Windows\SendTo\Rede.lnk"))
    }

    pub fn install(exe: &str) -> io::Result<()> {
        for (key, verb) in KEYS {
            let label = VERBS
                .iter()
                .find(|v| v.0 == verb)
                .map_or_else(String::new, |(_, en, es, _)| tr!("{en}", "{es}"));
            run("reg", &["add", key, "/ve", "/d", &label, "/f"], &[])?;
            run("reg", &["add", key, "/v", "Icon", "/d", exe, "/f"], &[])?;
            let command = format!("\"{exe}\" {verb} -- \"%1\"");
            let sub = format!(r"{key}\command");
            run("reg", &["add", &sub, "/ve", "/d", &command, "/f"], &[])?;
        }
        // El guion es fijo: las rutas van por el entorno, no dentro del texto.
        let script = "$s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:REDE_LNK); \
                      $s.TargetPath = $env:REDE_EXE; $s.Arguments = 'send --'; $s.Save()";
        let link = send_to()?;
        run(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", script],
            &[("REDE_LNK", &link.to_string_lossy()), ("REDE_EXE", exe)],
        )
    }

    pub fn installed() -> bool {
        run("reg", &["query", KEYS[0].0], &[]).is_ok()
    }

    pub fn uninstall() -> io::Result<()> {
        for (key, _) in KEYS {
            if run("reg", &["query", key], &[]).is_ok() {
                run("reg", &["delete", key, "/f"], &[])?;
            }
        }
        match std::fs::remove_file(send_to()?) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(not(windows))]
mod explorer {
    use std::io::{self, ErrorKind};

    pub fn install(_: &str) -> io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }

    pub fn installed() -> bool {
        false
    }

    pub fn uninstall() -> io::Result<()> {
        Err(ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    const ODD: &str = "/opt/a b/it's \"q\" $x `y` 100% ñ\\/rede-app";

    #[test]
    fn se_instalan_y_se_quitan_solo_los_suyos() {
        let t = tempfile::tempdir().unwrap();
        let other = t.path().join(".local/share/kio/servicemenus/otro.desktop");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        std::fs::write(&other, "x").unwrap();
        for desktop in [Kde, Plasmoid, Nautilus, Nemo, Finder] {
            assert!(!installed(desktop, t.path()));
            write(desktop, t.path(), Path::new(ODD)).unwrap();
            assert!(installed(desktop, t.path()), "{desktop:?}");
            uninstall(desktop, t.path()).unwrap();
            assert!(!installed(desktop, t.path()), "{desktop:?}");
            uninstall(desktop, t.path()).unwrap();
        }
        assert!(other.exists());
        assert!(write(Kde, t.path(), Path::new("/a\nExec=x")).is_err());
        let gone = t.path().join("rede-app (deleted)");
        assert!(install(Kde, t.path(), &gone).is_err() && !installed(Kde, t.path()));
    }

    #[test]
    fn el_menu_de_kde_es_ejecutable_y_cita_la_ruta() {
        let t = tempfile::tempdir().unwrap();
        write(Kde, t.path(), Path::new(ODD)).unwrap();
        let dir = t.path().join(".local/share/kio/servicemenus");
        let send = dir.join("rede-send.desktop");
        assert_eq!(
            std::fs::metadata(&send).unwrap().permissions().mode() & 0o111,
            0o111
        );
        let text = std::fs::read_to_string(send).unwrap();
        let exec = r#"Exec="/opt/a b/it's \\"q\\" \\$x \\`y\\` 100%% ñ\\\\/rede-app" send -- %F"#;
        assert!(text.contains(exec), "{text}");
        let share = std::fs::read_to_string(dir.join("rede-share.desktop")).unwrap();
        assert!(share.contains("MimeType=inode/directory;"), "{share}");
    }

    #[test]
    fn la_accion_de_mac_pasa_las_rutas_tal_cual() {
        let t = tempfile::tempdir().unwrap();
        let exe = t.path().join("it's a $(x) \"app\"");
        let out = t.path().join("args");
        let fake = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n",
            sh_quote(out.to_str().unwrap())
        );
        std::fs::write(&exe, fake).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = mac_script(exe.to_str().unwrap(), "send") + "\nwait";
        let paths = ["-n", "a b", "100% ñ", "$(touch no) '\""];
        let status = Command::new("/bin/sh")
            .args(["-c", &script, "sh"])
            .args(paths)
            .status()
            .unwrap();
        assert!(status.success());
        let got = std::fs::read_to_string(out).unwrap();
        assert_eq!(
            got.lines().collect::<Vec<_>>(),
            [&["send", "--"], &paths[..]].concat()
        );
    }
}
