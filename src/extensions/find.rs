//! Finds extensions and works out how to start them.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::{
    config::{ExtensionConfig, Settings},
    paths::{self, Home, PROJECT_DIR},
    proc::{Shell, which},
    util::{sha256_hex, write_atomic},
};

/// Runs extensions that are JavaScript or TypeScript modules.
const HOST: &str = include_str!("host.mjs");
const SCRIPTS: &[&str] = &["js", "mjs", "cjs", "ts", "mts", "cts"];

/// An extension, and how to start it.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub name: String,
    /// The file or program, for people.
    pub origin: String,
    pub(super) program: String,
    pub(super) args: Vec<String>,
    pub(super) env: BTreeMap<String, String>,
}

/// Where to look for extensions.
pub struct Search {
    pub home: Home,
    /// The project, if it is trusted.
    pub project: Option<PathBuf>,
    /// From the settings, with complete paths.
    pub configured: Vec<ExtensionConfig>,
    /// From the command line.
    pub extra: Vec<PathBuf>,
    /// Use only what is on the command line.
    pub only_extra: bool,
    pub shell: Shell,
}

impl Search {
    /// Looks in the usual places. Those of the project count only if it is trusted.
    pub fn new(home: &Home, root: &Path, trusted: bool, settings: &Settings) -> Self {
        Self {
            home: home.clone(),
            project: trusted.then(|| root.to_owned()),
            configured: settings.extensions.clone(),
            extra: Vec::new(),
            only_extra: false,
            shell: Shell::find(settings.shell.as_deref()),
        }
    }

    /// Returns the extensions in the order in which they load, and what went wrong. Of two with the
    /// same name, the later one counts: a project can replace what the user has everywhere.
    pub fn run(&self) -> (Vec<Source>, Vec<String>) {
        let mut found: Vec<Source> = Vec::new();
        let mut problems = Vec::new();
        let mut add = |sources: Vec<Source>| {
            for source in sources {
                found.retain(|other| other.name != source.name);
                found.push(source);
            }
        };
        if !self.only_extra {
            add(self.in_folder(&self.home.join("extensions"), &mut problems));
            for config in &self.configured {
                match config {
                    ExtensionConfig::Path(path) => add(self.at(Path::new(path), &mut problems)),
                    ExtensionConfig::Command { name, command, args, env } => {
                        // For `node tool.js`, the script says more than the program.
                        let script = args.iter().find(|arg| !arg.starts_with('-'));
                        let default = || name_of(Path::new(script.unwrap_or(command)));
                        add(vec![Source {
                            name: name.clone().unwrap_or_else(default),
                            origin: format!("{command} {}", args.join(" ")).trim().to_owned(),
                            program: command.clone(),
                            args: args.clone(),
                            env: env.clone(),
                        }]);
                    }
                }
            }
            if let Some(project) = &self.project {
                let folder = project.join(PROJECT_DIR).join("extensions");
                add(self.in_folder(&folder, &mut problems));
            }
        }
        for path in &self.extra {
            add(self.at(path, &mut problems));
        }
        (found, problems)
    }

    /// Everything in a folder of extensions.
    fn in_folder(&self, folder: &Path, problems: &mut Vec<String>) -> Vec<Source> {
        extensions_in(folder).iter().flat_map(|path| self.at(path, problems)).collect()
    }

    /// The extension at a path. A package can hold several.
    fn at(&self, path: &Path, problems: &mut Vec<String>) -> Vec<Source> {
        let shown = paths::tilde(path);
        let name = name_of(path);
        let files = if path.is_dir() {
            let files = entry_points(path);
            if files.is_empty() {
                problems.push(format!(
                    "{shown} has no extension: it needs an index file, or a package.json that names one"
                ));
            }
            files
        } else {
            vec![path.to_owned()]
        };
        let alone = files.len() == 1;
        let mut sources = Vec::new();
        for file in files {
            let name = if alone { name.clone() } else { format!("{name}-{}", name_of(&file)) };
            let origin = paths::tilde(&file);
            match self.command(&file) {
                Ok((program, args)) => {
                    sources.push(Source { name, origin, program, args, env: BTreeMap::new() });
                }
                Err(problem) => {
                    problems.push(format!("The extension {origin} is off: {problem}"));
                }
            }
        }
        sources
    }

    /// The program and arguments that run a file.
    fn command(&self, file: &Path) -> Result<(String, Vec<String>), String> {
        if !file.is_file() {
            return Err("there is no such file".into());
        }
        let text = |path: &Path| path.to_string_lossy().into_owned();
        let need = |names: &[&str], what: &str| {
            let found = names.iter().find_map(|name| which(name));
            found.map(|path| text(&path)).ok_or_else(|| format!("{what} was not found"))
        };
        let kind = kind_of(file);
        Ok(match kind.as_str() {
            kind if SCRIPTS.contains(&kind) => {
                let host =
                    self.host().map_err(|error| format!("cannot write its host: {error}"))?;
                (need(&["node"], "Node.js, which runs it,")?, vec![text(&host), text(file)])
            }
            "py" => {
                let names: &[&str] =
                    if cfg!(windows) { &["python", "py"] } else { &["python3", "python"] };
                // Without -u, output waits in a buffer.
                (need(names, "Python, which runs it,")?, vec!["-u".into(), text(file)])
            }
            "sh" => (text(&self.shell.program), vec![text(file)]),
            _ if runs(file) => (text(file), Vec::new()),
            _ => return Err("it is neither a script nor a program".into()),
        })
    }

    /// Puts the host for JavaScript where Node.js can read it.
    fn host(&self) -> std::io::Result<PathBuf> {
        let version = &sha256_hex(HOST.as_bytes())[..8];
        let path = self.home.join("cache").join(format!("extension-host-{version}.mjs"));
        if std::fs::read(&path).ok().as_deref() != Some(HOST.as_bytes()) {
            write_atomic(&path, HOST.as_bytes())?;
        }
        Ok(path)
    }
}

fn kind_of(file: &Path) -> String {
    file.extension().unwrap_or_default().to_string_lossy().to_ascii_lowercase()
}

/// A short name: `hello` for `hello.ts`, `hello/` and `hello/index.ts`.
fn name_of(path: &Path) -> String {
    let stem = if path.is_dir() { path.file_name() } else { path.file_stem() };
    match stem.unwrap_or_default().to_string_lossy().into_owned() {
        index if index == "index" => path.parent().map(name_of).unwrap_or(index),
        name => name,
    }
}

/// The files and folders in a folder that are extensions. Anything else is skipped.
fn extensions_in(folder: &Path) -> Vec<PathBuf> {
    let entries = std::fs::read_dir(folder).into_iter().flatten().flatten();
    let mut entries: Vec<PathBuf> = entries.map(|entry| entry.path()).collect();
    entries.retain(|path| {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        !name.starts_with(['.', '_'])
            && name != "node_modules"
            && if path.is_dir() { !entry_points(path).is_empty() } else { runs(path) }
    });
    entries.sort();
    entries
}

/// Whether we know how to run a file.
fn runs(file: &Path) -> bool {
    let kind = kind_of(file);
    if SCRIPTS.contains(&kind.as_str()) {
        // Type declarations are not code.
        return !file.to_string_lossy().ends_with(".d.ts");
    }
    if matches!(kind.as_str(), "py" | "sh") {
        return true;
    }
    #[cfg(windows)]
    return matches!(kind.as_str(), "exe" | "cmd" | "bat");
    #[cfg(unix)]
    {
        use std::{io::Read as _, os::unix::fs::PermissionsExt as _};
        // Some file systems mark every file as executable, so look at how it begins as well.
        let mut start = [0; 4];
        let read = std::fs::File::open(file).and_then(|mut file| file.read_exact(&mut start));
        let is_program = matches!(
            &start,
            [b'#', b'!', ..] | b"\x7fELF" | b"\xcf\xfa\xed\xfe" | b"\xca\xfe\xba\xbe"
        );
        let mode = std::fs::metadata(file).map_or(0, |data| data.permissions().mode());
        read.is_ok() && is_program && mode & 0o111 != 0
    }
}

/// The files with which the extensions in a folder begin.
fn entry_points(folder: &Path) -> Vec<PathBuf> {
    let package: Value = std::fs::read(folder.join("package.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    // pi's packages list their files and folders in the same way.
    for owner in ["vh", "pi"] {
        if let Some(listed) = package[owner]["extensions"].as_array() {
            let mut files = Vec::new();
            for path in listed.iter().filter_map(Value::as_str) {
                let path = paths::normalize(&folder.join(path));
                if path.is_file() {
                    files.push(path);
                } else if path != folder {
                    let inside = extensions_in(&path);
                    files.extend(inside.into_iter().flat_map(|path| match path.is_dir() {
                        true => entry_points(&path),
                        false => vec![path],
                    }));
                }
            }
            return files;
        }
    }
    let main = package["main"].as_str().map(|main| paths::normalize(&folder.join(main)));
    let index = ["ts", "mts", "js", "mjs", "cjs", "py", "sh"];
    let index = index.map(|kind| folder.join(format!("index.{kind}")));
    index.into_iter().chain(main).find(|file| file.is_file()).into_iter().collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn write(path: PathBuf, text: &str) -> PathBuf {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn extensions_are_found_in_folders_and_settings() {
        let dir = tempfile::tempdir().unwrap();
        let (home, project) = (Home(dir.path().join("home")), dir.path().join("project"));
        let user = home.join("extensions");
        write(user.join("one.sh"), "");
        write(user.join("both.sh"), "");
        write(user.join("README.md"), "");
        write(user.join("types.d.ts"), "");
        write(user.join("_draft.sh"), "");
        write(user.join("empty/data.json"), "");
        write(user.join("folder/index.sh"), "");
        let package = json!({"pi": {"extensions": ["./src/a.sh", "./more"]}});
        write(user.join("pack/package.json"), &package.to_string());
        write(user.join("pack/src/a.sh"), "");
        write(user.join("pack/src/helper.sh"), "");
        write(user.join("pack/more/b/index.sh"), "");
        let own = write(project.join(".vocs-harness/extensions/both.sh"), "");
        let extra = write(dir.path().join("elsewhere/extra.sh"), "");
        let command = |command: &str, args: &[&str]| ExtensionConfig::Command {
            name: None,
            command: command.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            env: BTreeMap::new(),
        };
        let missing = ExtensionConfig::Path("/no/such/file.sh".into());
        let mut search = Search {
            home,
            project: None,
            configured: vec![
                command("my-program", &["--fast"]),
                command("node", &["--quiet", "lib/tool.js"]),
                missing,
            ],
            extra: vec![extra],
            only_extra: false,
            shell: Shell::find(None),
        };
        let names = |search: &Search| -> Vec<String> {
            search.run().0.into_iter().map(|source| source.name).collect()
        };
        let user = ["both", "folder", "one", "pack-a", "pack-b", "my-program", "tool", "extra"];
        assert_eq!(names(&search), user);
        let problems = search.run().1;
        assert_eq!(problems.len(), 1);
        assert!(problems[0].contains("there is no such file"), "{problems:?}");

        search.project = Some(project);
        let (found, _) = search.run();
        let both: Vec<&Source> = found.iter().filter(|source| source.name == "both").collect();
        assert_eq!(both.len(), 1);
        assert_eq!(Path::new(&both[0].args[0]), own);

        search.only_extra = true;
        assert_eq!(names(&search), ["extra"]);
    }
}
