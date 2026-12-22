//! `vh extensions`: which extensions there are, and whether they start.

use std::sync::Arc;

use serde_json::{Value, json};

use super::{
    admin::{current_dir, table},
    say,
    setup::NOT_TRUSTED,
};
use crate::{
    agent::Unattended,
    config,
    extensions::{Extensions, Place, Search},
    paths::{self, Home},
};

pub async fn run(as_json: bool) -> anyhow::Result<u8> {
    let home = Home::from_env();
    let cwd = current_dir()?;
    let loaded = config::load(&home, &cwd, None);
    let root = paths::project_root(&cwd);
    let search = Search::new(&home, &root, loaded.trusted, &loaded.settings);
    let place = Place::new(home.clone(), cwd, loaded.trusted, Arc::new(Unattended));
    let (extensions, problems) = Extensions::start(search, place).await;
    let list = extensions.list();
    if as_json {
        let list: Vec<Value> = list
            .iter()
            .map(|extension| {
                json!({
                    "name": extension.name(),
                    "origin": extension.origin(),
                    "adds": *extension.manifest(),
                })
            })
            .collect();
        let all = json!({"extensions": list, "problems": problems});
        say(serde_json::to_string_pretty(&all)?);
    } else {
        let rows = list.iter().map(|extension| {
            let adds = extension.manifest().describe();
            vec![extension.name().to_owned(), adds, extension.origin().to_owned()]
        });
        table(&rows.collect::<Vec<_>>());
        if list.is_empty() && problems.is_empty() {
            say(format!(
                "There are no extensions. They go into {}, or into .vocs-harness/extensions in a project.",
                paths::tilde(&home.join("extensions"))
            ));
        }
        for problem in &problems {
            say(problem);
        }
        if !problems.is_empty() {
            say(format!("What they print is in {}", paths::tilde(&extensions.logs())));
        }
        if loaded.needs_trust {
            say(NOT_TRUSTED);
        }
    }
    extensions.close().await;
    Ok(u8::from(!problems.is_empty()))
}
