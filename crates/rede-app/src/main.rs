//! La app de Rede. La ventana es solo un panel de control: el agente y el hub corren aparte, como
//! servicios que arrancan solos. Este mismo binario es el que ejecutan esos servicios
//! (`rede-app agent` y `rede-app hub`), sin ventana.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod archivos;
mod commands;

use rede_core::config;
use rede_core::discover::{self, Kind};
use rede_core::tr;
use std::io;
use std::net::IpAddr;
use std::process::ExitCode;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, WindowEvent};

const PORT: u16 = 7070;

/// Sin ventana: lo que ejecuta el arranque automático.
fn service(role: &str, args: &[String]) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let home = config::rede_home()?;
    if role == "agent" {
        if args.iter().any(|a| a == "--background") {
            config::create_home(&home)?;
            rede_core::service::detach_console(&home.join("agent.log"))?;
        }
        return runtime.block_on(rede_agent::run());
    }
    let value = |flag: &str| args.iter().skip_while(|a| *a != flag).nth(1);
    let bind: IpAddr = value("--bind")
        .and_then(|a| a.parse().ok())
        .unwrap_or(IpAddr::from([127, 0, 0, 1]));
    let port: u16 = value("--port").and_then(|a| a.parse().ok()).unwrap_or(PORT);
    if !bind.is_loopback() && !args.iter().any(|a| a == "--no-mdns") {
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
    let names = args
        .windows(2)
        .filter(|w| w[0] == "--name")
        .map(|w| w[1].clone())
        .collect();
    runtime.block_on(rede_hub::serve(bind, port, names))
}

fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn tray_menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let open = MenuItem::with_id(
        app,
        "abrir",
        tr!("Open Rede", "Abrir Rede"),
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(app, "salir", tr!("Quit", "Salir"), true, None::<&str>)?;
    Menu::with_items(app, &[&open, &quit])
}

/// Tras cambiar de idioma.
fn retranslate_tray(app: &AppHandle) -> tauri::Result<()> {
    if let Some(tray) = app.tray_by_id("rede") {
        tray.set_menu(Some(tray_menu(app)?))?;
    }
    Ok(())
}

fn tray(app: &AppHandle) -> tauri::Result<()> {
    let mut icon = TrayIconBuilder::with_id("rede")
        .menu(&tray_menu(app)?)
        .tooltip("Rede")
        .on_menu_event(|app, event| match event.id.as_ref() {
            "abrir" => show(app),
            "salir" => app.exit(0),
            _ => {}
        });
    // Uno propio, pequeño y con margen: el de la ventana se ve mal en algunos paneles.
    icon = icon.icon(tauri::image::Image::from_bytes(include_bytes!(
        "../icons/tray.png"
    ))?);
    icon.build(app)?;
    Ok(())
}

fn window() -> io::Result<()> {
    // Una sola ventana a la vez.
    // shortcut: abrirla otra vez no trae la primera al frente; usar tauri-plugin-single-instance.
    let home = config::rede_home()?;
    config::create_home(&home)?;
    let lock = std::fs::File::create(home.join("app.lock"))?;
    lock.try_lock().map_err(|_| {
        io::Error::other(tr!(
            "Rede is already open: look for it in the tray",
            "Rede ya está abierta: búscala en la bandeja"
        ))
    })?;
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(archivos::Sesion::default())
        .invoke_handler(tauri::generate_handler![
            commands::estado,
            commands::ajustes,
            commands::elegir,
            commands::buscar,
            commands::emparejar,
            commands::emparejar_aqui,
            commands::anadir_carpeta,
            commands::quitar_carpeta,
            commands::activar,
            commands::contrasena,
            commands::invitar,
            commands::olvidar,
            commands::abrir_archivos,
            archivos::entrar,
            archivos::salir,
            archivos::equipos_hub,
            archivos::listar,
            archivos::descargar,
            archivos::mostrar_descarga,
        ])
        .setup(|app| {
            tauri::async_runtime::spawn_blocking(commands::first_run);
            // Sin bandeja (algunos escritorios Linux), cerrar la ventana cierra la app.
            match tray(app.handle()) {
                Ok(()) => {
                    if let Some(window) = app.get_webview_window("main") {
                        let hidden = window.clone();
                        window.on_window_event(move |event| {
                            if let WindowEvent::CloseRequested { api, .. } = event {
                                api.prevent_close();
                                let _ = hidden.hide();
                            }
                        });
                    }
                }
                Err(e) => eprintln!(
                    "{}",
                    tr!(
                        "warning: no system tray ({e})",
                        "aviso: no hay bandeja ({e})"
                    )
                ),
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .map_err(io::Error::other)
}

fn main() -> ExitCode {
    rede_core::i18n::reload();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some(role @ ("agent" | "hub")) => service(role, &args),
        _ => window(),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn la_web_no_interpreta_texto_ajeno() {
        let texts = include_str!("../web/i18n.js");
        let texts: serde_json::Value = serde_json::from_str(
            texts
                .split_once("window.TEXTS = ")
                .unwrap()
                .1
                .trim()
                .trim_end_matches(';'),
        )
        .unwrap();
        let keys = |lang: &str| texts[lang].as_object().unwrap().keys().collect::<Vec<_>>();
        assert_eq!(keys("en"), keys("es"), "faltan textos en un idioma");
        let html = include_str!("../web/index.html");
        for key in html.split("data-i18n=\"").skip(1) {
            let key = key.split('"').next().unwrap();
            assert!(texts["en"][key].is_string(), "sin texto: {key}");
        }
        let js = include_str!("../web/app.js");
        for bad in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
            "eval(",
        ] {
            assert!(!js.contains(bad), "{bad}");
        }
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let csp = conf["app"]["security"]["csp"].as_str().unwrap();
        assert!(!csp.contains("unsafe") && !csp.contains("https:") && !csp.contains('*'));
    }
}
