//! La app de Rede. La ventana es solo un panel de control: el agente y el hub corren aparte, como
//! servicios que arrancan solos. Este mismo binario es el que ejecutan esos servicios
//! (`rede-app agent` y `rede-app hub`), sin ventana.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod archivos;
mod commands;
mod llavero;
mod tailscale;
mod traslado;
mod visor;

use rede_core::config;
use rede_core::service::{HubArgs, Role};
use rede_core::tr;
use std::io;
use std::process::ExitCode;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, WindowEvent};

/// Sin ventana: lo que ejecuta el arranque automático.
fn service(role: &str, args: &[String]) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    if role == Role::Agent.name() {
        if args.iter().any(|a| a == "--background") {
            rede_core::service::background_log()?;
        }
        return runtime.block_on(rede_agent::run());
    }
    runtime.block_on(rede_hub::run(HubArgs::from_args(args)))
}

fn show(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        // Escondida en la bandeja o minimizada: se trae al frente.
        let _ = window.unminimize();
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
    config::create_home(&config::rede_home()?)?;
    tauri::Builder::default()
        // Una sola ventana a la vez: abrir Rede otra vez trae la que ya hay al frente.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show(app)
        }))
        .plugin(tauri_plugin_dialog::init())
        .register_asynchronous_uri_scheme_protocol("rede", |ctx, request, responder| {
            let app = ctx.app_handle().clone();
            tauri::async_runtime::spawn(async move {
                responder.respond(visor::serve(app, request).await);
            });
        })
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
            commands::bandeja,
            commands::abrir_bandeja,
            archivos::entrar,
            archivos::entrar_guardada,
            archivos::salir,
            archivos::equipos_hub,
            archivos::listar,
            archivos::buscar_archivos,
            archivos::descargar,
            archivos::descargar_varios,
            archivos::cancelar,
            archivos::mostrar_descarga,
            archivos::enviar,
            archivos::enviar_soltado,
            archivos::reenviar,
            archivos::ver_texto,
            commands::anadir_soltado,
            tailscale::tailscale,
            tailscale::tailscale_configurar,
        ])
        .setup(|app| {
            tauri::async_runtime::spawn_blocking(commands::first_run);
            if let Some(window) = app.get_webview_window("main") {
                let handle = app.handle().clone();
                window.on_window_event(move |event| {
                    if let WindowEvent::DragDrop(drag) = event {
                        archivos::arrastre(&handle, drag);
                    }
                });
            }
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
    if let Ok(home) = config::rede_home() {
        rede_core::i18n::reload(&home);
    }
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
