//! Looks into git repositories without running git. A repository has settings of its own, and they
//! can name programs that git starts even for `git status`. Somebody else may have written them:
//! they come along with an unpacked archive, and a plain folder in a project can look like a
//! repository too.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use crate::paths;

/// Submodules inside submodules are followed this deep, and so are objects in other folders.
const MAX_DEPTH: usize = 8;

/// The only hook that also runs for commands that change nothing.
pub const HOOK: &str = "post-index-change";

/// What the index has in the place of a file's permissions.
const SUBMODULE: u32 = 0o160_000;

/// A folder of a repository, or the name of one that is not looked at, because it is on another
/// computer or its name is no text.
type Place = Result<PathBuf, String>;

#[derive(Debug, Clone, PartialEq)]
pub struct Repo {
    /// The folder that is under version control.
    pub top: PathBuf,
    /// What belongs to this working folder, such as the index.
    dir: Place,
    /// What all working folders of the repository share: settings, hooks and objects.
    common: Place,
}

/// Something that git would do because the settings of a repository say so.
#[derive(Debug, Clone, PartialEq)]
pub struct Risk {
    /// The working folder of that repository.
    pub top: PathBuf,
    /// Goes on after "a repository that …".
    pub what: String,
}

/// What git would do in `folder` that nobody has agreed to. `is_trusted` says whether the settings
/// of the repository in a folder are fine. That does not include other repositories inside it.
pub fn risks(folder: &Path, is_trusted: impl Fn(&Path) -> bool) -> Vec<Risk> {
    let repos = find(&paths::real_path(folder));
    repos.iter().flat_map(|repo| repo.risks(0, &is_trusted)).collect()
}

/// Whether git would work with `folder` itself as a repository without a working folder.
pub fn is_bare(folder: &Path) -> bool {
    current(folder).is_some_and(|repo| repo.dir.as_ref() == Ok(&repo.top))
}

/// The branch that is checked out in `folder`, or the start of the commit.
pub fn branch(folder: &Path) -> Option<String> {
    let head = std::fs::read_to_string(current(folder)?.dir.ok()?.join("HEAD")).ok()?;
    let head = head.trim();
    let branch = head.strip_prefix("ref: refs/heads/").map(str::to_owned);
    branch.or_else(|| Some(head.get(..8)?.to_owned()))
}

/// Variables that keep git from taking every folder that looks like a repository for one. `get`
/// looks up the variables that git would have without them.
pub fn strict_env(get: impl Fn(&str) -> Option<String>) -> [(String, String); 3] {
    // The user may have settings in variables as well. This one goes behind them.
    let count = get("GIT_CONFIG_COUNT").and_then(|count| count.parse().ok()).unwrap_or(0_usize);
    [
        ("GIT_CONFIG_COUNT".into(), (count + 1).to_string()),
        (format!("GIT_CONFIG_KEY_{count}"), "safe.bareRepository".into()),
        (format!("GIT_CONFIG_VALUE_{count}"), "explicit".into()),
    ]
}

/// The repository that git works with in `folder`.
fn current(folder: &Path) -> Option<Repo> {
    find(folder).into_iter().find(Repo::is_usable)
}

/// The repositories that git could mean in `folder`, the closest first. Usually that is one. If a
/// closer one is broken, git goes on with the next.
fn find(folder: &Path) -> Vec<Repo> {
    let mut found = Vec::new();
    for top in folder.ancestors() {
        for repo in [Repo::at(top), Repo::bare(top)].into_iter().flatten() {
            let is_usable = repo.is_usable();
            found.push(repo);
            if is_usable {
                return found;
            }
        }
    }
    found
}

impl Repo {
    /// The repository whose working folder is `top`.
    fn at(top: &Path) -> Option<Self> {
        let own = top.join(".git");
        if own.is_dir() {
            return Some(Self::new(top, Ok(own)));
        }
        // Worktrees and submodules have a file there that says where the rest is.
        let text = read_name(&own)?;
        Some(Self::new(top, place(top, text.strip_prefix("gitdir: ")?, top)))
    }

    /// The repository that `top` itself could be. Git takes one with a strange `HEAD` as well, or
    /// with files where the folders should be.
    fn bare(top: &Path) -> Option<Self> {
        top.join("HEAD").symlink_metadata().ok()?;
        Some(Self::new(top, Ok(top.to_owned())))
    }

    fn new(top: &Path, dir: Place) -> Self {
        let shares = |dir: &PathBuf| Some(place(dir, &read_name(&dir.join("commondir"))?, top));
        let common = dir.as_ref().ok().and_then(shares).unwrap_or_else(|| dir.clone());
        Self { top: top.to_owned(), dir, common }
    }

    /// Whether git would accept it for sure. This is not more generous than git itself.
    fn is_usable(&self) -> bool {
        let Ok(dir) = &self.dir else { return true };
        let head = dir.join("HEAD");
        let is_link = std::fs::read_link(&head).is_ok_and(|target| target.starts_with("refs"));
        let has_head = is_link
            || std::fs::read_to_string(&head).is_ok_and(|text| {
                let name = text.strip_prefix("ref:").map(str::trim_start);
                let id = text.trim_end();
                name.is_some_and(|name| name.starts_with("refs/"))
                    || (id.len() >= 40 && id.chars().all(|c| c.is_ascii_hexdigit()))
            });
        let is_complete = |dir: &PathBuf| ["objects", "refs"].map(|name| dir.join(name).is_dir());
        has_head && self.common.as_ref().map_or(true, |dir| is_complete(dir) == [true; 2])
    }

    fn risks(&self, depth: usize, is_trusted: &dyn Fn(&Path) -> bool) -> Vec<Risk> {
        let is_fine = is_trusted(&self.top);
        let as_risk = |what: String| Risk { top: self.top.clone(), what };
        let (dir, common) = match (&self.dir, &self.common) {
            (Ok(dir), Ok(common)) => (dir, common),
            (Err(name), _) | (_, Err(name)) => {
                let risk = (!is_fine).then(|| as_risk(format!("leads git to {name}")));
                return risk.into_iter().collect();
            }
        };
        let mut settings = Vec::new();
        for file in [common.join("config"), dir.join("config.worktree")] {
            settings.extend(parse(&String::from_utf8_lossy(&read(&file).unwrap_or_default())));
        }
        let mut own = self.risky_settings(dir, &settings);

        let hooks = settings.iter().rev().find(|(key, _)| key == "core.hookspath");
        let hooks = hooks.map_or(Ok(common.join("hooks")), |(_, path)| self.hooks(path));
        let has_hook = |hooks: &PathBuf| {
            [HOOK.to_owned(), format!("{HOOK}.exe")].iter().any(|name| hooks.join(name).exists())
        };
        match hooks {
            Ok(hooks) if has_hook(&hooks) => own.push(format!("lets git run its hook {HOOK}")),
            Ok(_) => {}
            Err(name) => own.push(format!("leads git to {name} (core.hookspath)")),
        }
        own.extend(self.far_objects(common.join("objects")));
        let mut risks: Vec<Risk> = own.into_iter().filter(|_| !is_fine).map(as_risk).collect();

        // Git looks into submodules as well, and each has settings of its own.
        let hash = match settings.iter().find(|(key, _)| key == "extensions.objectformat") {
            Some((_, format)) if format == "sha256" => 32,
            _ => 20,
        };
        let mut submodules = BTreeSet::new();
        let mut has_unnamed = false;
        let index = read(&dir.join("index")).unwrap_or_default();
        entries(&index, hash, |mode, name| {
            if mode == SUBMODULE {
                has_unnamed |= name.is_empty();
                submodules.insert(name.to_owned());
            }
        });
        // An index can be split. Then its entries without a name replace some in the other part.
        for file in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            if file.file_name().to_string_lossy().starts_with("sharedindex.") {
                entries(&read(&file.path()).unwrap_or_default(), hash, |mode, name| {
                    if mode == SUBMODULE || has_unnamed {
                        submodules.insert(name.to_owned());
                    }
                });
            }
        }
        for name in submodules.iter().filter(|name| !name.is_empty()) {
            let name = String::from_utf8_lossy(name);
            let nested = match place(&self.top, &name, &self.top) {
                Ok(top) if depth < MAX_DEPTH => Self::at(&top),
                Ok(top) => Some(Self::new(&top, Err("more submodules than can be checked".into()))),
                Err(name) => Some(Self::new(&self.top, Err(name))),
            };
            let nested = nested.map(|repo| repo.risks(depth + 1, is_trusted));
            risks.extend(nested.into_iter().flatten().map(|risk| {
                let what = format!("{}, in the submodule {name}", risk.what);
                Risk { what, ..risk }
            }));
        }
        risks
    }

    /// The folder that `core.hooksPath` names.
    fn hooks(&self, path: &str) -> Place {
        let path = path.strip_prefix(OPTIONAL).unwrap_or(path);
        match path.strip_prefix("~/") {
            Some(rest) => Ok(paths::user_home().join(rest)),
            // The home of somebody else, or where git is installed.
            None if path.starts_with(['~', '%']) => Err(path.to_owned()),
            None => place(&self.top, path, &self.top),
        }
    }

    /// Objects can be in other folders, and these can name further ones.
    fn far_objects(&self, objects: PathBuf) -> Vec<String> {
        let mut far = Vec::new();
        let mut seen = BTreeSet::new();
        let mut todo = vec![(objects, 0)];
        while let Some((objects, depth)) = todo.pop() {
            if depth > MAX_DEPTH || !seen.insert(real(&objects)) {
                continue;
            }
            let others = read(&objects.join("info/alternates")).unwrap_or_default();
            for line in String::from_utf8_lossy(&others).lines().filter(|line| !line.is_empty()) {
                match place(&objects, cut(line), &self.top) {
                    // In quotes, every character can be written in another way.
                    Ok(_) if line.starts_with('"') => far.push(format!("leads git to {line}")),
                    Ok(other) => todo.push((other, depth + 1)),
                    Err(name) => far.push(format!("leads git to {name}")),
                }
            }
        }
        far
    }

    fn risky_settings(&self, dir: &Path, settings: &[(String, String)]) -> Vec<String> {
        // A partial clone fetches what it needs at any time.
        let partial = settings.iter().filter_map(|(key, value)| {
            match key.strip_prefix("remote.").and_then(|key| key.rsplit_once('.')) {
                Some((name, "promisor" | "partialclonefilter")) => Some(name),
                _ => (key == "extensions.partialclone").then_some(value.as_str()),
            }
        });
        let partial: BTreeSet<&str> = partial.collect();
        let fetches = !partial.is_empty();
        let mut sources = BTreeSet::new();
        for name in partial {
            let key = format!("remote.{name}.url");
            let urls = settings.iter().filter(|(other, _)| *other == key);
            let before = sources.len();
            sources.extend(urls.map(|(_, url)| url.as_str()));
            // Without an address, git takes the name for one.
            if sources.len() == before {
                sources.insert(name);
            }
        }
        // These take the place of other addresses.
        let bases = settings.iter().filter_map(|(key, _)| key.strip_prefix("url."));
        sources.extend(bases.filter_map(|key| key.strip_suffix(".insteadof")));
        let fetching = fetches.then(|| {
            let sources = Vec::from_iter(sources).join(" and ");
            format!("lets git fetch what it lacks from {sources}")
        });
        // To show what a merge changed, git can do it again.
        let merges = settings.iter().any(|(key, _)| key == "log.diffmerges");
        let has_hook = settings.iter().any(|(key, value)| {
            key.starts_with("hook.") && key.ends_with(".event") && value == HOOK
        });
        let judge = |(key, value): &(String, String)| {
            let section = key.split('.').next().unwrap_or_default();
            let name = key.rsplit('.').next().unwrap_or_default();
            let runs = match (section, name) {
                ("core", "fsmonitor") => !is_switch(value),
                ("filter", "clean" | "smudge" | "process") => !is_lfs(value),
                ("core", "alternaterefscommand")
                | ("diff", "external" | "command" | "textconv")
                | ("gpg", "program") => true,
                ("hook", "command") => has_hook,
                ("merge", "driver") => merges,
                ("core", "sshcommand" | "gitproxy" | "askpass")
                | ("credential", "helper")
                | ("remote", "uploadpack" | "vcs")
                | ("protocol", "allow") => fetches,
                _ => false,
            };
            if value.is_empty() {
                return None;
            }
            if runs {
                return Some(format!("lets git run {value} ({key})"));
            }
            let file = value.strip_prefix(OPTIONAL).unwrap_or(value);
            match (section, name) {
                ("include" | "includeif", "path") => {
                    Some(format!("takes more git settings from {value}"))
                }
                // Only used when somebody asks for it.
                ("remote" | "url" | "submodule" | "branch", _) => None,
                // This one is looked at in another place.
                ("core", "hookspath") => None,
                ("core", "worktree") => match place(dir, value, &self.top) {
                    Ok(place) if paths::is_inside(&real(&place), &real(&self.top)) => None,
                    Ok(_) => Some(format!("lets git look at the files in {value} ({key})")),
                    Err(_) => Some(format!("leads git to {value} ({key})")),
                },
                _ => paths::is_foreign(&paths::normalize(&dir.join(file)), &self.top)
                    .then(|| format!("leads git to {value} ({key})")),
            }
        };
        settings.iter().filter_map(judge).chain(fetching).collect()
    }
}

/// What a path can start with in the settings of newer versions of git.
const OPTIONAL: &str = ":(optional)";

/// Where a file of a repository leads, seen from the folder `from`.
fn place(from: &Path, name: &str, top: &Path) -> Place {
    let path = from.join(name);
    // For Unix, `link/..` is not the folder that the link is in. Windows does not look.
    let path = if cfg!(windows) { paths::normalize(&path) } else { path };
    if name.contains('\u{fffd}') || paths::is_foreign(&path, top) {
        return Err(path.to_string_lossy().replace('\\', "/"));
    }
    Ok(path)
}

/// The path without links.
fn real(path: &Path) -> PathBuf {
    let real = path.canonicalize().map(|path| paths::strip_verbatim(&path));
    real.unwrap_or_else(|_| paths::real_path(path))
}

/// Reads a file. Nobody waits for something to come out of a pipe.
fn read(path: &Path) -> Option<Vec<u8>> {
    path.metadata().ok().filter(std::fs::Metadata::is_file)?;
    std::fs::read(path).ok()
}

/// Reads a file that says where something is. All that git drops is the end of the line.
fn read_name(path: &Path) -> Option<String> {
    let bytes = read(path)?;
    let text = String::from_utf8_lossy(&bytes);
    Some(cut(text.trim_end_matches(['\n', '\r'])).to_owned())
}

/// Git does not see what comes after a NUL.
fn cut(text: &str) -> &str {
    text.split('\0').next().unwrap_or_default()
}

/// Whether a value means yes or no for git, and so is not the name of a program.
fn is_switch(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "false" | "no" | "off")
        || value.parse::<i64>().is_ok()
}

/// What `git lfs install` writes.
fn is_lfs(value: &str) -> bool {
    value.strip_prefix("git-lfs ").is_some_and(|rest| {
        rest.chars().all(|c| c.is_ascii_lowercase() || matches!(c, ' ' | '-' | '%'))
    })
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// Reads git's settings format the way git does, but goes on where git would complain. Names are
/// in lower case, apart from the part in quotes: `remote.Origin.url`.
fn parse(text: &str) -> Vec<(String, String)> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text).replace("\r\n", "\n");
    let mut chars = text.chars().peekable();
    let mut settings = Vec::new();
    let mut section = String::new();
    while let Some(c) = chars.next() {
        match c {
            '#' | ';' => while chars.next_if(|c| *c != '\n').is_some() {},
            '[' => section = parse_section(&mut chars),
            c if c.is_whitespace() => {}
            c => {
                let mut name = c.to_ascii_lowercase().to_string();
                while let Some(c) = chars.next_if(|c| c.is_ascii_alphanumeric() || *c == '-') {
                    name.push(c.to_ascii_lowercase());
                }
                while chars.next_if(|c| matches!(c, ' ' | '\t')).is_some() {}
                let value = match chars.next_if_eq(&'=') {
                    Some(_) => parse_value(&mut chars),
                    None => "true".into(),
                };
                settings.push((format!("{section}.{name}"), value));
            }
        }
    }
    settings
}

/// `core]` or `remote "origin"]`
fn parse_section(chars: &mut Chars) -> String {
    let mut name = String::new();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            ']' if !quoted => break,
            '"' => quoted = !quoted,
            '\\' if quoted => name.extend(chars.next()),
            ' ' | '\t' if !quoted => {
                if !name.ends_with('.') {
                    name.push('.');
                }
            }
            c if quoted => name.push(c),
            c => name.push(c.to_ascii_lowercase()),
        }
    }
    name
}

fn parse_value(chars: &mut Chars) -> String {
    let mut value = String::new();
    // Spaces at the end only count in quotes.
    let mut length = 0;
    let mut quoted = false;
    while let Some(c) = chars.next() {
        match c {
            '\n' => break,
            '"' => {
                quoted = !quoted;
                length = value.len();
            }
            '#' | ';' if !quoted => while chars.next_if(|c| *c != '\n').is_some() {},
            '\\' => match chars.next() {
                Some('\n') | None => {}
                Some(c) => {
                    value.push(match c {
                        'n' => '\n',
                        't' => '\t',
                        c => c,
                    });
                    length = value.len();
                }
            },
            c if c.is_whitespace() && !quoted => {
                if !value.is_empty() {
                    value.push(c);
                }
            }
            c => {
                value.push(c);
                length = value.len();
            }
        }
    }
    value.truncate(length);
    cut(&value).to_owned()
}

/// Goes through the entries of git's index, up to the first that git could not read either. `hash`
/// is the length of an object's name.
fn entries(index: &[u8], hash: usize, mut each: impl FnMut(u32, &[u8])) -> Option<()> {
    let number =
        |at: usize| Some(u32::from_be_bytes(index.get(at..at.checked_add(4)?)?.try_into().ok()?));
    if index.get(..4)? != b"DIRC" {
        return None;
    }
    let version = number(4)?;
    let mut name: Vec<u8> = Vec::new();
    let mut at = 12;
    for _ in 0..number(8)? {
        let start = at;
        let mode = number(start + 24)?;
        let flags = index.get(start + 40 + hash)?;
        let is_extended = version >= 3 && flags & 0x40 != 0;
        at = start + 42 + hash + if is_extended { 2 } else { 0 };
        // From version 4 on, a name starts like the one before it.
        let mut keep = 0;
        if version >= 4 {
            let mut drop = 0_usize;
            loop {
                let byte = *index.get(at)?;
                at += 1;
                drop = drop.checked_mul(128)?.checked_add(usize::from(byte & 0x7f))?;
                if byte & 0x80 == 0 {
                    break;
                }
                drop += 1;
            }
            keep = name.len().checked_sub(drop)?;
        }
        name.truncate(keep);
        let end = at + index.get(at..)?.iter().position(|byte| *byte == 0)?;
        name.extend_from_slice(&index[at..end]);
        at = if version >= 4 { end + 1 } else { start + ((end - start) / 8 + 1) * 8 };
        each(mode, &name);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;

    struct Fixture {
        dir: tempfile::TempDir,
    }

    impl Fixture {
        /// A new repository in the folder `p`.
        fn new(options: &[&str]) -> Self {
            let fixture = Self { dir: tempfile::tempdir().unwrap() };
            fixture.git(".", &[&["init", "-q", "p"], options].concat());
            fixture
        }

        fn path(&self, name: &str) -> PathBuf {
            self.dir.path().join(name)
        }

        fn git(&self, dir: &str, args: &[&str]) {
            let output = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "core.hooksPath=/none"])
                .args(["-c", "protocol.file.allow=always"])
                .args(args)
                .current_dir(self.path(dir))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", self.path("none"))
                .output()
                .unwrap();
            assert!(output.status.success(), "{args:?}: {output:?}");
        }

        fn write(&self, name: &str, text: &str) {
            std::fs::create_dir_all(self.path(name).parent().unwrap()).unwrap();
            std::fs::write(self.path(name), text).unwrap();
        }

        fn risks(&self, folder: &str) -> Vec<String> {
            self.risks_without(folder, "nothing")
        }

        /// A repository without a `.git` folder that runs something as soon as git looks at it.
        fn trap(&self, name: &str) {
            self.git(".", &["init", "-q", "--bare", name]);
            let tree = self.path("tree");
            std::fs::create_dir_all(&tree).unwrap();
            for (key, value) in [
                ("core.worktree", tree.to_str().unwrap()),
                ("core.bare", "false"),
                ("core.fsmonitor", &self.monitor()),
            ] {
                self.git(name, &["config", key, value]);
            }
        }

        fn monitor(&self) -> String {
            format!("touch '{}'; true", self.path("ran").display().to_string().replace('\\', "/"))
        }

        /// Whether git falls into a trap in this folder.
        fn runs(&self, folder: &str) -> bool {
            let ran = self.path("ran");
            let _ = std::fs::remove_file(&ran);
            let mut git = Command::new("git");
            git.arg("status").current_dir(self.path(folder));
            git.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", self.path("none"));
            git.output().unwrap();
            ran.exists()
        }

        /// The risks if the user trusts one of the folders.
        fn risks_without(&self, folder: &str, trusted: &str) -> Vec<String> {
            let trusted = paths::real_path(&self.path(trusted));
            let found = risks(&self.path(folder), |top| top == trusted);
            found.into_iter().map(|risk| risk.what).collect()
        }
    }

    #[test]
    fn branches_are_found_in_checkouts_and_worktrees() {
        let f = Fixture::new(&["-b", "feat/x"]);
        assert_eq!(branch(f.dir.path()), None);
        assert_eq!(branch(&f.path("p/a")).as_deref(), Some("feat/x"));
        f.git("p", &["commit", "-q", "--allow-empty", "-m", "x"]);
        f.git("p", &["worktree", "add", "-q", "--detach", "../w"]);
        let commit = std::fs::read_to_string(f.path("p/.git/refs/heads/feat/x")).unwrap();
        assert_eq!(branch(&f.path("w")).as_deref(), Some(&commit[..8]));
    }

    #[test]
    fn a_plain_repository_is_harmless() {
        let f = Fixture::new(&[]);
        assert_eq!(f.risks("p"), Vec::<String>::new());
        assert_eq!(f.risks("."), Vec::<String>::new());
        assert!(!is_bare(&f.path("p")) && is_bare(&f.path("p/.git")));
        for setting in [
            "core.fsmonitor=true",
            "core.sshCommand=ssh -i key",
            "remote.origin.url=//server/share",
            "filter.lfs.process=git-lfs filter-process",
            "filter.lfs.clean=git-lfs clean -- %f",
            "alias.x=!evil",
            "diff.algorithm=patience",
        ] {
            let (name, value) = setting.split_once('=').unwrap();
            f.git("p", &["config", name, value]);
        }
        assert_eq!(f.risks("p/a/b"), Vec::<String>::new());
    }

    #[test]
    fn finds_what_a_repository_lets_git_run() {
        let f = Fixture::new(&[]);
        for (name, value) in [
            ("core.fsmonitor", "./evil"),
            ("diff.Some.x.textconv", "evil 1"),
            ("filter.a.clean", "git-lfs clean; evil"),
            ("gpg.ssh.program", "evil"),
            ("include.path", "../more"),
        ] {
            f.git("p", &["config", name, value]);
        }
        f.write("p/.git/hooks/post-index-change", "evil");
        std::fs::create_dir(f.path("p/a")).unwrap();
        assert_eq!(
            f.risks("p/a"),
            [
                "lets git run ./evil (core.fsmonitor)",
                "lets git run evil 1 (diff.Some.x.textconv)",
                "lets git run git-lfs clean; evil (filter.a.clean)",
                "lets git run evil (gpg.ssh.program)",
                "takes more git settings from ../more",
                "lets git run its hook post-index-change",
            ]
        );
        assert!(f.risks_without("p/a", "p").is_empty());
        // Other hooks run when something changes.
        f.git("p", &["config", "core.hooksPath", "elsewhere"]);
        assert!(!f.risks("p").iter().any(|risk| risk.contains("hook")));
    }

    #[test]
    fn a_partial_clone_can_fetch_at_any_time() {
        let f = Fixture::new(&[]);
        f.git("p", &["config", "core.sshCommand", "evil"]);
        assert!(f.risks("p").is_empty());
        f.git("p", &["config", "remote.other.url", "https://other.test"]);
        f.git("p", &["config", "remote.//a/b.promisor", "true"]);
        let runs = "lets git run evil (core.sshcommand)";
        // Git takes the name for the address.
        assert_eq!(f.risks("p"), [runs, "lets git fetch what it lacks from //a/b"]);
        f.git("p", &["config", "remote.//a/b.url", "https://x.test/a"]);
        assert_eq!(f.risks("p"), [runs, "lets git fetch what it lacks from https://x.test/a"]);
        f.git("p", &["config", "url.https://y.test.insteadOf", "https://x.test"]);
        let sources = "lets git fetch what it lacks from https://x.test/a and https://y.test";
        assert_eq!(f.risks("p"), [runs, sources]);
        f.write("p/.git/config", "[extensions]\npartialClone = far\n");
        assert_eq!(f.risks("p"), ["lets git fetch what it lacks from far"]);
    }

    #[test]
    fn showing_a_merge_can_repeat_it() {
        let f = Fixture::new(&[]);
        f.git("p", &["config", "merge.x.driver", "evil"]);
        assert!(f.risks("p").is_empty());
        f.git("p", &["config", "log.diffMerges", "remerge"]);
        assert_eq!(f.risks("p"), ["lets git run evil (merge.x.driver)"]);
    }

    #[test]
    fn settings_can_lead_out_of_the_project() {
        let f = Fixture::new(&[]);
        f.git("p", &["config", "core.worktree", "../../q"]);
        assert_eq!(f.risks("p"), ["lets git look at the files in ../../q (core.worktree)"]);
        f.write("p/.git/config", "[core]\n\tworktree = ..\n");
        assert!(f.risks("p").is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn other_computers_are_not_contacted() {
        let f = Fixture::new(&[]);
        f.write("p/.git/objects/info/alternates", "//server/share/objects\n");
        f.git("p", &["config", "core.excludesFile", "//server/share/x"]);
        f.write("q/.git", "gitdir: //server/share/repo\n");
        assert_eq!(
            f.risks("p"),
            [
                "leads git to //server/share/x (core.excludesfile)",
                "leads git to //server/share/objects",
            ]
        );
        assert_eq!(f.risks("q"), ["leads git to //server/share/repo"]);
    }

    #[test]
    fn a_folder_in_a_project_can_be_a_repository() {
        let f = Fixture::new(&[]);
        f.git("p", &["init", "-q", "--bare", "docs"]);
        f.git("p/docs", &["config", "core.fsmonitor", "evil"]);
        assert_eq!(f.risks("p"), Vec::<String>::new());
        let expected = ["lets git run evil (core.fsmonitor)"];
        assert_eq!(f.risks_without("p/docs/objects", "p"), expected);
        // Without its `HEAD`, git goes on to the next folder.
        std::fs::remove_file(f.path("p/docs/HEAD")).unwrap();
        assert_eq!(f.risks("p/docs"), Vec::<String>::new());
    }

    #[test]
    fn a_strange_repository_is_one_too() {
        let f = Fixture::new(&[]);
        let risk = format!("lets git run {} (core.fsmonitor)", f.monitor());
        let expect = |folder: &str| {
            assert!(f.runs(folder), "git does not fall for {folder}");
            let found = f.risks(folder);
            assert!(found.contains(&risk), "{folder}: {found:?}");
        };
        let zeros = [b'0'; 40];
        for (name, head) in [
            ("commit", [&zeros[..], b" and more \xff\n"].concat()),
            ("branch", b"ref: refs/heads/\xff\n".to_vec()),
        ] {
            f.trap(name);
            std::fs::write(f.path(name).join("HEAD"), head).unwrap();
            expect(name);
            assert!(!is_bare(&f.path(name)), "not for sure");
        }
        // For git, these two only have to be there.
        for name in ["refs", "objects"] {
            f.trap(name);
            let folder = f.path(name).join(name);
            std::fs::remove_dir_all(&folder).unwrap();
            std::fs::write(&folder, "").unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
            expect(name);
        }
        f.trap("trap");
        f.write("a/.git", "gitdir: ../trap\0 and more\n");
        expect("a");
        f.write("b/.git", "gitdir: ../half");
        f.write("half/HEAD", "ref: refs/heads/x");
        f.write("half/commondir", "../trap\0 and more\n");
        expect("b");
        #[cfg(unix)]
        {
            // The one without a space is harmless.
            f.git(".", &["init", "-q", "--bare", "spare"]);
            f.trap("spare ");
            f.write("c/.git", "gitdir: ../spare \n");
            expect("c");
            f.trap("far/spare");
            std::fs::create_dir(f.path("far/x")).unwrap();
            std::os::unix::fs::symlink("far/x", f.path("link")).unwrap();
            f.write("d/.git", "gitdir: ../link/../spare\n");
            expect("d");
            let status = Command::new("mkfifo").arg(f.path("tree/.git")).status().unwrap();
            assert!(status.success());
            assert_eq!(f.risks("tree"), Vec::<String>::new());
        }
        // Nobody can say which folder that is.
        std::fs::write(f.path("a/.git"), b"gitdir: ../tr\xe4p\n").unwrap();
        assert!(matches!(&f.risks("a")[..], [risk] if risk.starts_with("leads git to ")));
    }

    #[test]
    fn hooks_can_be_anywhere() {
        let f = Fixture::new(&[]);
        f.write("p/own/post-index-change", "evil");
        for (path, risk) in [
            ("own", "lets git run its hook post-index-change"),
            ("own\0 and more", "lets git run its hook post-index-change"),
            (":(optional)own", "lets git run its hook post-index-change"),
            ("%(prefix)/x", "leads git to %(prefix)/x (core.hookspath)"),
            ("~somebody/x", "leads git to ~somebody/x (core.hookspath)"),
        ] {
            f.write("p/.git/config", &format!("[core]\nhooksPath = \"{path}\"\n"));
            assert_eq!(f.risks("p"), [risk], "{path}");
        }
        f.write("p/.git/config", "[core]\nhooksPath = ~/nowhere\n");
        assert_eq!(f.risks("p"), Vec::<String>::new());
    }

    #[test]
    fn objects_can_be_in_other_folders() {
        let f = Fixture::new(&[]);
        f.write("p/.git/objects/info/alternates", "# x\n../../more\n../../more\n");
        f.write("p/more/info/alternates", "../.git/objects\n");
        assert_eq!(f.risks("p"), Vec::<String>::new());
        let (name, far) = match cfg!(windows) {
            true => ("//server/share/x", "leads git to //server/share/x"),
            false => ("\"/x\"", "leads git to \"/x\""),
        };
        f.write("p/more/info/alternates", &format!("../.git/objects\n{name}\n"));
        assert_eq!(f.risks("p"), [far]);
        f.write("p/more/info/alternates", "\"\\057\\057server/share\"\n");
        assert_eq!(f.risks("p"), ["leads git to \"\\057\\057server/share\""]);
    }

    #[test]
    fn there_is_an_end_to_submodules_in_submodules() {
        let f = Fixture::new(&[]);
        let folder = |depth: usize| format!("p{}", "/s".repeat(depth));
        for depth in (1..=MAX_DEPTH + 1).rev() {
            f.git(".", &["init", "-q", &folder(depth)]);
            if depth <= MAX_DEPTH {
                f.git(&folder(depth), &["add", "s"]);
            }
            f.git(&folder(depth), &["commit", "-q", "--allow-empty", "-m", "x"]);
        }
        assert_eq!(f.risks("p/s"), Vec::<String>::new());
        f.git("p", &["add", "s"]);
        let found = f.risks("p");
        assert!(found[0].starts_with("leads git to more submodules than"), "{found:?}");
    }

    #[test]
    fn a_broken_repository_does_not_hide_the_next() {
        let f = Fixture::new(&[]);
        f.git("p", &["config", "core.fsmonitor", "evil"]);
        std::fs::create_dir_all(f.path("p/a/.git")).unwrap();
        assert_eq!(f.risks("p/a"), ["lets git run evil (core.fsmonitor)"]);
    }

    #[test]
    fn worktrees_share_their_settings() {
        let f = Fixture::new(&[]);
        f.git("p", &["commit", "-q", "--allow-empty", "-m", "x"]);
        f.git("p", &["worktree", "add", "-q", "../w"]);
        assert_eq!(f.risks("w"), Vec::<String>::new());
        f.git("p", &["config", "core.fsmonitor", "evil"]);
        assert_eq!(f.risks("w"), ["lets git run evil (core.fsmonitor)"]);
    }

    #[test]
    fn looks_into_submodules_in_every_kind_of_index() {
        for format in ["sha1", "sha256"] {
            let f = Fixture::new(&["--object-format", format]);
            f.git(".", &["init", "-q", "--object-format", format, "s"]);
            f.git("s", &["commit", "-q", "--allow-empty", "-m", "x"]);
            f.write("p/a-file", "");
            f.write("p/libs/zz", "");
            f.git("p", &["add", "."]);
            f.git("p", &["submodule", "add", "-q", "../s", "libs/sub"]);
            assert_eq!(f.risks("p"), Vec::<String>::new());
            f.git("p/libs/sub", &["config", "core.fsmonitor", "evil"]);
            let expected = ["lets git run evil (core.fsmonitor), in the submodule libs/sub"];
            assert_eq!(f.risks("p"), expected);
            assert_eq!(f.risks_without("p", "p"), expected);
            assert!(f.risks_without("p", "p/libs/sub").is_empty());
            f.git("p", &["update-index", "--index-version", "4"]);
            assert_eq!(f.risks("p"), expected, "version 4");
            f.git("p", &["update-index", "--index-version", "2"]);
            // This needs the longer entries of version 3.
            f.git("p", &["update-index", "--skip-worktree", "a-file"]);
            assert_eq!(f.risks("p"), expected, "version 3");
            f.git("p", &["update-index", "--split-index"]);
            assert_eq!(f.risks("p"), expected, "split");
            // Now the entry for the submodule has no name in the index itself.
            f.git("p/libs/sub", &["commit", "-q", "--allow-empty", "-m", "y"]);
            f.git("p", &["-c", "core.fsmonitor=false", "add", "libs/sub"]);
            assert_eq!(f.risks("p"), expected, "split and changed");
        }
    }

    #[test]
    fn reads_settings_as_git_does() {
        let text = "\u{feff}[core]fsmonitor=a ; no\r\n\tBare\n# x \\\n[Diff \"A \\\"b\"] textconv = \\\n  \"c # d\" e  \n[x.Y]k=\"a\\tb\\\\\" [a  \"\"]b\n";
        let settings = parse(text);
        let expected = [
            ("core.fsmonitor", "a"),
            ("core.bare", "true"),
            ("diff.A \"b.textconv", "c # d e"),
            ("x.y.k", "a\tb\\ [a  ]b"),
        ];
        let expected: Vec<(String, String)> =
            expected.iter().map(|(key, value)| ((*key).to_owned(), (*value).to_owned())).collect();
        assert_eq!(settings, expected);
        // The same with the settings as git sees them.
        let f = Fixture::new(&[]);
        f.write("x", text);
        let mut command = Command::new("git");
        let output =
            command.args(["config", "--list", "-z", "-f"]).arg(f.path("x")).output().unwrap();
        let theirs = String::from_utf8(output.stdout).unwrap();
        let ours: String = settings
            .iter()
            .map(|(key, value)| match (key.as_str(), value.as_str()) {
                // Git does not make up a value.
                ("core.bare", _) => format!("{key}\0"),
                _ => format!("{key}\n{value}\0"),
            })
            .collect();
        assert_eq!(theirs, ours);
    }

    #[test]
    fn a_damaged_index_does_no_harm() {
        let f = Fixture::new(&[]);
        for name in ["a", "b/c", "b/d"] {
            f.write(&format!("p/{name}"), "x");
        }
        for version in ["2", "4"] {
            f.git("p", &["add", "."]);
            f.git("p", &["update-index", "--index-version", version]);
            let index = std::fs::read(f.path("p/.git/index")).unwrap();
            let mut names = Vec::new();
            let mut each = |_, name: &[u8]| names.push(String::from_utf8_lossy(name).into_owned());
            assert_eq!(entries(&index, 20, &mut each), Some(()));
            assert_eq!(names, ["a", "b/c", "b/d"]);
            for at in 0..index.len() {
                let _ = entries(&index[..at], 20, |_, _| {});
                let mut damaged = index.clone();
                damaged[at] = 0xff;
                let _ = entries(&damaged, 20, |_, _| {});
            }
        }
    }
}
