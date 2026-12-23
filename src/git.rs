//! Looks into git repositories without running git. A repository has settings of its own, and they
//! can name programs that git starts even for `git status`. Somebody else may have written them:
//! they come along with an unpacked archive, and a plain folder in a project can look like a
//! repository too.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use crate::paths;

/// Submodules inside submodules are followed this deep.
const MAX_DEPTH: usize = 8;

/// The only hook that also runs for commands that change nothing.
const HOOK: &str = "post-index-change";

/// What the index has in the place of a file's permissions.
const SUBMODULE: u32 = 0o160_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Repo {
    /// The folder that is under version control.
    pub top: PathBuf,
    /// What belongs to this working folder, such as the index.
    dir: PathBuf,
    /// What all working folders of the repository share: settings, hooks and objects.
    common: PathBuf,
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
    find(folder).first().is_some_and(|repo| repo.dir == repo.top)
}

/// The branch that is checked out in `folder`, or the start of the commit.
pub fn branch(folder: &Path) -> Option<String> {
    let repo = find(folder).into_iter().find(Repo::is_usable)?;
    if repo.other_computer().is_some() {
        return None;
    }
    let head = std::fs::read_to_string(repo.dir.join("HEAD")).ok()?;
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
            return Some(Self::new(top, own));
        }
        // Worktrees and submodules have a file there that says where the rest is.
        let text = std::fs::read_to_string(own).ok()?;
        let dir = text.strip_prefix("gitdir:")?.trim();
        Some(Self::new(top, paths::normalize(&top.join(dir))))
    }

    fn bare(top: &Path) -> Option<Self> {
        Some(Self::new(top, top.to_owned())).filter(Self::is_usable)
    }

    fn new(top: &Path, dir: PathBuf) -> Self {
        let mut common = dir.clone();
        if !paths::is_foreign(&dir, top)
            && let Ok(text) = std::fs::read_to_string(dir.join("commondir"))
        {
            common = paths::normalize(&dir.join(text.trim()));
        }
        Self { top: top.to_owned(), dir, common }
    }

    /// Whether git would accept it. This is not more generous than git itself.
    fn is_usable(&self) -> bool {
        if paths::is_foreign(&self.dir, &self.top) {
            return true;
        }
        let head = self.dir.join("HEAD");
        let is_link = std::fs::read_link(&head).is_ok_and(|target| target.starts_with("refs"));
        let has_head = is_link
            || std::fs::read_to_string(&head).is_ok_and(|text| {
                let name = text.strip_prefix("ref:").map(str::trim_start);
                let id = text.trim_end();
                name.is_some_and(|name| name.starts_with("refs/"))
                    || (id.len() >= 40 && id.chars().all(|c| c.is_ascii_hexdigit()))
            });
        let is_complete = || ["objects", "refs"].iter().all(|name| self.common.join(name).is_dir());
        has_head && (self.other_computer().is_some() || is_complete())
    }

    fn other_computer(&self) -> Option<&Path> {
        [&*self.dir, &*self.common].into_iter().find(|dir| paths::is_foreign(dir, &self.top))
    }

    fn risks(&self, depth: usize, is_trusted: &dyn Fn(&Path) -> bool) -> Vec<Risk> {
        let is_fine = is_trusted(&self.top);
        let as_risk = |what: String| Risk { top: self.top.clone(), what };
        if let Some(dir) = self.other_computer() {
            let place = dir.to_string_lossy().replace('\\', "/");
            let risk = (!is_fine).then(|| as_risk(format!("leads git to {place}")));
            return risk.into_iter().collect();
        }
        let read = |path: PathBuf| std::fs::read(path).unwrap_or_default();
        let mut settings = Vec::new();
        for file in [self.common.join("config"), self.dir.join("config.worktree")] {
            settings.extend(parse(&String::from_utf8_lossy(&read(file))));
        }
        let mut own = self.risky_settings(&settings);

        let hooks = settings.iter().rev().find(|(key, _)| key == "core.hookspath");
        let hooks = match hooks {
            Some((_, path)) => paths::resolve(&self.top, path),
            None => self.common.join("hooks"),
        };
        if !paths::is_foreign(&hooks, &self.top)
            && [HOOK.to_owned(), format!("{HOOK}.exe")].iter().any(|name| hooks.join(name).exists())
        {
            own.push(format!("lets git run its hook {HOOK}"));
        }

        let objects = self.common.join("objects");
        let alternates = read(objects.join("info/alternates"));
        for line in String::from_utf8_lossy(&alternates).lines() {
            if paths::is_foreign(&objects.join(line), &self.top) {
                own.push(format!("leads git to {line}"));
            }
        }
        let mut risks: Vec<Risk> = own.into_iter().filter(|_| !is_fine).map(as_risk).collect();

        // Git looks into submodules as well, and each has settings of its own.
        let hash = match settings.iter().find(|(key, _)| key == "extensions.objectformat") {
            Some((_, format)) if format == "sha256" => 32,
            _ => 20,
        };
        let mut submodules = BTreeSet::new();
        let mut has_unnamed = false;
        entries(&read(self.dir.join("index")), hash, |mode, name| {
            if mode == SUBMODULE {
                has_unnamed |= name.is_empty();
                submodules.insert(name.to_owned());
            }
        });
        // An index can be split. Then its entries without a name replace some in the other part.
        for file in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            if file.file_name().to_string_lossy().starts_with("sharedindex.") {
                entries(&read(file.path()), hash, |mode, name| {
                    if mode == SUBMODULE || has_unnamed {
                        submodules.insert(name.to_owned());
                    }
                });
            }
        }
        for name in submodules.iter().filter(|name| !name.is_empty() && depth < MAX_DEPTH) {
            let name = String::from_utf8_lossy(name);
            let nested = Self::at(&self.top.join(&*name));
            let nested = nested.map(|repo| repo.risks(depth + 1, is_trusted));
            risks.extend(nested.into_iter().flatten().map(|risk| {
                let what = format!("{}, in the submodule {name}", risk.what);
                Risk { what, ..risk }
            }));
        }
        risks
    }

    fn risky_settings(&self, settings: &[(String, String)]) -> Vec<String> {
        // A partial clone fetches what it needs at any time.
        let fetches = settings.iter().any(|(key, _)| {
            key.ends_with(".promisor")
                || key.ends_with(".partialclonefilter")
                || key == "extensions.partialclone"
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
            let place = paths::normalize(&self.dir.join(value));
            match (section, name) {
                ("include" | "includeif", "path") => {
                    Some(format!("takes more git settings from {value}"))
                }
                // Only used when somebody asks for it.
                ("remote" | "url" | "submodule" | "branch", _) => None,
                _ if paths::is_foreign(&place, &self.top) => {
                    Some(format!("leads git to {value} ({key})"))
                }
                ("core", "worktree")
                    if !paths::is_inside(
                        &paths::real_path(&place),
                        &paths::real_path(&self.top),
                    ) =>
                {
                    Some(format!("lets git look at the files in {value} ({key})"))
                }
                _ => None,
            }
        };
        settings.iter().filter_map(judge).collect()
    }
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
    value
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
        f.git("p", &["config", "remote.origin.promisor", "true"]);
        assert_eq!(f.risks("p"), ["lets git run evil (core.sshcommand)"]);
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
        // Without its `refs`, git goes on to the next folder.
        std::fs::remove_dir_all(f.path("p/docs/refs")).unwrap();
        assert_eq!(f.risks("p/docs"), Vec::<String>::new());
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
