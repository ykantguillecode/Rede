//! `rede briefcase`: mantener una carpeta igual en dos equipos.

use crate::{BriefcaseCmd, ask, run_async, secret};
use rede_agent::briefcase::{self, Update};
use rede_agent::web::{self, Target};
use rede_core::config::{self, Config, display_path};
use rede_core::device::Key;
use rede_core::tr;
use std::io::{self, ErrorKind};
use std::path::Path;

/// El maletín que se ha dicho: el principio de su código o el nombre de su carpeta.
fn find(cfg: &Config, said: &str) -> io::Result<String> {
    let found: Vec<&String> = cfg
        .briefcases
        .iter()
        .filter(|(id, b)| {
            id.starts_with(said) || b.dir.file_name().is_some_and(|name| name == said)
        })
        .map(|(id, _)| id)
        .collect();
    match found[..] {
        [id] if !said.is_empty() => Ok(id.clone()),
        _ => Err(io::Error::new(
            ErrorKind::NotFound,
            tr!(
                "no single briefcase matches {said:?}: see `rede briefcase list`",
                "no hay un solo maletín que sea {said:?}: mira `rede briefcase list`"
            ),
        )),
    }
}

pub(crate) fn run(home: &Path, cmd: BriefcaseCmd) -> io::Result<()> {
    let user_home = config::user_home()?;
    match cmd {
        BriefcaseCmd::Add { dir, device } => {
            let _lock = config::lock(home)?;
            let mut cfg = Config::load(home, &user_home)?;
            let (id, dir) = cfg.add_briefcase(home, &user_home, &dir, &device, None)?;
            cfg.save(home)?;
            println!(
                "{}",
                tr!(
                    "{} is now a briefcase with {device}. On {device} run, with this device's name:\n  rede briefcase accept {id} <folder> <this device>",
                    "{} ya es un maletín con {device}. En {device} ejecuta, con el nombre de este equipo:\n  rede briefcase accept {id} <carpeta> <este equipo>",
                    display_path(&dir)
                )
            );
        }
        BriefcaseCmd::Accept { code, dir, device } => {
            let _lock = config::lock(home)?;
            let mut cfg = Config::load(home, &user_home)?;
            let (_, dir) = cfg.add_briefcase(home, &user_home, &dir, &device, Some(&code))?;
            cfg.save(home)?;
            println!(
                "{}",
                tr!(
                    "{} is the copy of that briefcase. Update it from either device with `rede briefcase update`",
                    "{} es la copia de ese maletín. Actualízalo desde cualquiera de los dos con `rede briefcase update`",
                    display_path(&dir)
                )
            );
        }
        BriefcaseCmd::List => {
            for (id, b) in Config::load(home, &user_home)?.briefcases {
                let role = if b.original {
                    tr!("original", "original")
                } else {
                    tr!("copy", "copia")
                };
                println!("{}\t{role}\t{}\t{}", &id[..8], b.peer, display_path(&b.dir));
            }
        }
        BriefcaseCmd::Remove { briefcase } => {
            let _lock = config::lock(home)?;
            let mut cfg = Config::load(home, &user_home)?;
            cfg.remove_briefcase(home, &find(&cfg, &briefcase)?)?;
            cfg.save(home)?;
            println!(
                "{}",
                tr!(
                    "Removed. No file of yours has been deleted.",
                    "Quitado. No se ha borrado ningún archivo tuyo."
                )
            );
        }
        BriefcaseCmd::Status { briefcase } => return update(home, &user_home, &briefcase, None),
        BriefcaseCmd::Update {
            briefcase,
            yes,
            allow_deletions,
        } => return update(home, &user_home, &briefcase, Some((yes, allow_deletions))),
    }
    Ok(())
}

fn confirmed(question: &str) -> io::Result<bool> {
    let answer = ask(question)?.to_lowercase();
    Ok(matches!(answer.as_str(), "y" | "yes" | "s" | "si" | "sí"))
}

fn show(found: &Update) {
    let lines = briefcase::describe(&found.plan, &found.peer);
    if lines.is_empty() {
        println!(
            "{}",
            tr!(
                "Both folders are the same.",
                "Las dos carpetas están igual."
            )
        );
    }
    for line in lines {
        // Los nombres vienen del otro equipo: sin códigos que muevan el cursor o tapen líneas.
        println!("  {}", line.replace(char::is_control, "?"));
    }
    if found.plan.mass {
        println!(
            "{}",
            tr!(
                "WARNING: many files have disappeared on one side. Check that it is what you want.",
                "AVISO: han desaparecido muchos archivos en un lado. Mira que sea lo que quieres."
            )
        );
    }
}

/// `apply`: `None` solo enseña; `Some((sin preguntar, borrados permitidos))` aplica.
fn update(
    home: &Path,
    user_home: &Path,
    said: &str,
    apply: Option<(bool, bool)>,
) -> io::Result<()> {
    let id = find(&Config::load(home, user_home)?, said)?;
    let key = Key::load(home)?;
    let target = Target {
        pin: key.pin()?,
        addr: key.hub,
    };
    let password = secret(&tr!("Hub password: ", "Contraseña del hub: "))?;
    run_async(async {
        let cookie = web::login(&target, &password).await?;
        let done = async {
            let found = briefcase::prepare(home, user_home, &id, &target, &cookie).await?;
            show(&found);
            let Some((yes, mut mass)) = apply else {
                return Ok(());
            };
            if !yes && !confirmed(&tr!("Apply it? [y/N] ", "¿Lo aplico? [s/N] "))? {
                return Ok(());
            }
            if found.plan.mass && !mass && !yes {
                mass = confirmed(&tr!(
                    "Really send that many files to the trash? [y/N] ",
                    "¿Seguro que mando tantos archivos a la papelera? [s/N] "
                ))?;
                if !mass {
                    return Ok(());
                }
            }
            let done = found.apply(mass).await?;
            println!(
                "{}",
                tr!("{} changes made", "{} cambios hechos", done.applied)
            );
            if done.failed.is_empty() {
                return Ok(());
            }
            for failed in &done.failed {
                eprintln!("  {}", failed.replace(char::is_control, "?"));
            }
            Err(io::Error::other(tr!(
                "some changes could not be made; nothing was lost: update again",
                "algunos cambios no se han podido hacer; no se ha perdido nada: vuelve a actualizar"
            )))
        }
        .await;
        let _ = web::logout(&target, &cookie).await;
        done
    })
}
