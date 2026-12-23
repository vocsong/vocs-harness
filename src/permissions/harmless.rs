//! Knows the commands that only read, so that they can run without a question.
//!
//! Everything that is harmless is listed here: programs, their options, and what their arguments
//! are. What is not listed asks. The other way round, one forgotten option that writes a file or
//! starts a program would be enough to do anything.

use super::shell::{Command, Word, git_options};

/// What a harmless command looks at, and what else has to be right before it can run.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Reads {
    /// The files and folders that it names.
    pub paths: Vec<String>,
    /// Something with a variable in it that could be any file.
    pub unknown: Option<String>,
    /// Folders that it goes to first, one after the other, as with `git -C`.
    pub folders: Vec<String>,
    /// It only looks at its arguments, so it does not matter where it runs.
    pub only_prints: bool,
    /// Because of a pattern like `*`, it would take a file called `-delete` for an option.
    pub takes_options: bool,
    /// It also reads what links in a folder lead to.
    pub follows_links: bool,
    /// If the project has one of these files, it starts another version of the program.
    pub versions: &'static [&'static str],
    /// A variable that it can show, if that probably is a secret.
    pub secret: Option<String>,
}

/// What the arguments of a program are, apart from its options.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Takes {
    Files,
    /// One file at most, because it writes to the second. Options have to come first.
    OneFile,
    /// First a pattern, and then files. With one of these options, all are files.
    Pattern(&'static [&'static str]),
    /// Texts, whatever they look like.
    Texts,
}

use Takes::{Files, OneFile, Pattern, Texts};

const GREP: Takes = Pattern(&["e", "f", "--regexp", "--file"]);

/// Programs with their options, in a short form: `-abc` are three options. Signs at the end say what
/// follows: `=` a text, `@` a file to read, and `?` a text without a space before it, or nothing.
/// `!` means that links are followed, `-#` is a number, and `*` stands for all options.
///
/// Systems differ. If an option takes a value on some of them only, it is listed without one, so
/// that the value counts as a file.
const PROGRAMS: &[(&str, Takes, &str)] = &[
    (": true false echo exit basename dirname seq sleep tr whoami id uname nproc free", Texts, "*"),
    ("pwd", Texts, "-LP"),
    ("hostname", Texts, "-s"),
    ("uptime", Texts, "-ps --pretty --since"),
    ("printenv", Texts, "-0 --null"),
    ("cd", Files, "-LPe"),
    ("command", Files, "-vV"),
    ("which", Files, "-as --all"),
    ("type", Files, "-afptP"),
    (
        "ls",
        Files,
        "-aAbBcCdDeEfFgGhHiIklmnNoOpPqQrRsStTuUvwWxXyZ01 -L! --all --almost-all --author --block-size= \
         --classify? --color? --context --dereference! --dereference-command-line --directory \
         --escape --file-type --format= --full-time --group-directories-first --hide= \
         --hide-control-chars --human-readable --hyperlink? --ignore= --ignore-backups \
         --indicator-style= --inode --kibibytes --literal --no-group --numeric-uid-gid \
         --quote-name --quoting-style= --recursive --reverse --show-control-chars --si --size \
         --sort= --tabsize= --time= --time-style= --width= --zero",
    ),
    (
        "cat",
        Files,
        "-AbeEnstTuv --number --number-nonblank --show-all --show-ends --show-nonprinting \
         --show-tabs --squeeze-blank",
    ),
    ("tac", Files, "-br -s= --before --regex --separator="),
    ("rev", Files, "-0 --zero"),
    (
        "nl",
        Files,
        "-p -bdfhilnsvw= --body-numbering= --footer-numbering= --header-numbering= \
         --join-blank-lines= --line-increment= --no-renumber --number-format= --number-separator= \
         --number-width= --section-delimiter= --starting-line-number=",
    ),
    ("head", Files, "-# -qvz -cn= --bytes= --lines= --quiet --silent --verbose --zero-terminated"),
    (
        "tail",
        Files,
        "-# -fFqrvz -bcns= --bytes= --follow? --lines= --pid= --quiet --retry --silent \
         --sleep-interval= --verbose --zero-terminated",
    ),
    ("wc", Files, "-clLmw --bytes --chars --lines --max-line-length --total= --words"),
    (
        "cut",
        Files,
        "-nswz -bcdf= --bytes= --characters= --complement --delimiter= --fields= \
         --only-delimited --output-delimiter= --zero-terminated",
    ),
    ("paste", Files, "-sz -d= --delimiters= --serial --zero-terminated"),
    (
        "join",
        Files,
        "-iz -12aejotv= --check-order --header --ignore-case --nocheck-order --zero-terminated",
    ),
    (
        "comm",
        Files,
        "-123iz --check-order --nocheck-order --output-delimiter= --total --zero-terminated",
    ),
    (
        "cmp",
        Files,
        "-bhlsxz -in= --bytes= --ignore-initial= --print-bytes --quiet --silent --verbose",
    ),
    (
        "column",
        Files,
        "-deJLntx -cEHNORsTWo= --fillrows --json --keep-empty-lines --output-separator= \
         --output-width= --separator= --table --table-columns= --table-header-repeat --table-hide= \
         --table-name= --table-noextreme= --table-noheadings --table-order= --table-right= \
         --table-truncate= --table-wrap=",
    ),
    ("fold", Files, "-# -bcs -w= --bytes --characters --spaces --width="),
    ("expand unexpand", Files, "-# -ai -t= --all --first-only --initial --tabs="),
    (
        "od",
        Files,
        "-abcdDefFhHiIlLoOsvxX -AjNtS= -w? --address-radix= --endian= --format= \
         --output-duplicates --read-bytes= --skip-bytes= --strings? --traditional --width?",
    ),
    (
        "hexdump hd",
        Files,
        "-bcCdovxX -ens= --canonical --format= --length= --no-squeezing --one-byte-char \
         --one-byte-hex --one-byte-octal --skip= --two-bytes-decimal --two-bytes-hex \
         --two-bytes-octal",
    ),
    (
        "uniq",
        OneFile,
        "-# -cdDiuz -fsw= --all-repeated? --check-chars= --count --group? --ignore-case --repeated \
         --skip-chars= --skip-fields= --unique --zero-terminated",
    ),
    (
        "sort",
        Files,
        "-bcCdfghiMmnrRsuVz -kSt= --batch-size= --buffer-size= --check? --debug \
         --dictionary-order --field-separator= --general-numeric-sort --human-numeric-sort \
         --ignore-case --ignore-leading-blanks --ignore-nonprinting --key= --merge --month-sort \
         --numeric-sort --parallel= --random-sort --reverse --sort= --stable --unique \
         --version-sort --zero-terminated",
    ),
    (
        "du",
        Files,
        "-0abcDhHklmPsSx -BdIt= -L! --all --apparent-size --block-size= --bytes --count-links \
         --dereference! --dereference-args --exclude= --human-readable --inodes --max-depth= \
         --no-dereference --null --one-file-system --separate-dirs --si --summarize --threshold= \
         --time? --time-style= --total",
    ),
    (
        "df",
        Files,
        "-aghHiklmnPtTY -Bx= --all --block-size= --exclude-type= --human-readable --inodes --local \
         --no-sync --output? --portability --print-type --si --total --type=",
    ),
    (
        "stat",
        Files,
        "-fFlLnqrstx -c= --cached= --dereference --file-system --format= --printf= --terse",
    ),
    (
        "realpath",
        Files,
        "-eELmPqsz --canonicalize --canonicalize-existing --canonicalize-missing --logical \
         --no-symlinks --physical --quiet --relative-base@ --relative-to@ --strip --zero",
    ),
    (
        "readlink",
        Files,
        "-efmnqsvz --canonicalize --canonicalize-existing --canonicalize-missing --no-newline \
         --quiet --silent --verbose --zero",
    ),
    (
        "md5sum sha1sum sha224sum sha256sum sha384sum sha512sum b2sum",
        Files,
        "-btz -l= --binary --length= --tag --text --zero",
    ),
    ("shasum", Files, "-0bptU -a= --algorithm= --binary --tag --text"),
    ("md5", Files, "-nqr"),
    (
        "cksum",
        Files,
        "-z -al= --algorithm= --base64 --debug --length= --raw --tag --untagged --zero",
    ),
    (
        "strings",
        Files,
        "-# -adfow -enst= --all --bytes= --data --encoding= --include-all-whitespace \
         --output-separator= --print-file-name --radix=",
    ),
    (
        "file",
        Files,
        "-0bhiIkLnNrsv -eFP= --apple --brief --dereference --exclude= --extension --keep-going \
         --mime --mime-encoding --mime-type --no-buffer --no-dereference --no-pad --parameter= \
         --print0 --raw --separator= --special-files",
    ),
    (
        "tree",
        Files,
        "-aACcdDfFghiJNnpqQrsStuUvxX -ILP= -l! --charset= --device --dirsfirst --du --fflinks \
         --filelimit= --filesfirst --gitignore --ignore-case --inodes --matchdirs --metafirst \
         --nolinks --noreport --prune --si --sort= --timefmt=",
    ),
    (
        "date",
        Texts,
        "-juR -dvz= -I? -r@ --date= --debug --iso-8601? --reference@ --resolution --rfc-2822 \
         --rfc-3339= --rfc-email --uct --universal --utc",
    ),
    (
        "ps",
        Texts,
        "-aAcdefFhHjlLmMNrsTVwWxy -CgGopOqtuU= --cols= --columns= --cumulative --deselect \
         --forest --format= --group= --headers --no-headers --pid= --ppid= --quick-pid= --rows= \
         --sort= --tty= --user= --width=",
    ),
    (
        "grep egrep fgrep",
        GREP,
        "-# -abcEFGhHIiLlnopPqrsTuUVvwxyzZ -ABCdDem= -f@ -RS! --after-context= --basic-regexp \
         --before-context= --binary --binary-files= --byte-offset --color? --colour? --context? \
         --count --dereference-recursive! --devices= --directories= --exclude= --exclude-dir= \
         --exclude-from@ --extended-regexp --file@ --files-with-matches --files-without-match \
         --fixed-strings --group-separator= --ignore-case --include= --initial-tab --invert-match \
         --label= --line-buffered --line-number --line-regexp --max-count= --no-filename \
         --no-group-separator --no-ignore-case \
         --no-messages --null --null-data --only-matching --perl-regexp --quiet --recursive \
         --regexp= --silent --text --with-filename --word-regexp",
    ),
    (
        "diff",
        Files,
        "-# -abBcdeEHinNpPqrstTuvwyZ -CDFILSUxW= --brief --color? --context? --ed --exclude= \
         --expand-tabs --horizon-lines= --ifdef= --ignore-all-space --ignore-blank-lines \
         --ignore-case --ignore-file-name-case --ignore-matching-lines= --ignore-space-change \
         --ignore-tab-expansion --ignore-trailing-space --initial-tab --label= --left-column \
         --minimal --new-file --no-dereference --no-ignore-file-name-case --normal --palette= --rcs \
         --recursive --report-identical-files --show-c-function --show-function-line= \
         --side-by-side --speed-large-files --starting-file= --strip-trailing-cr \
         --suppress-blank-empty --suppress-common-lines --tabsize= --text \
         --unidirectional-new-file --unified? --width=",
    ),
    (
        "rg",
        Pattern(&["e", "f", "--regexp", "--file", "--files", "--type-list"]),
        "-0.abcFhHiIlnNopPqsSuUvVwx -ABCdeEgjmMrtT= -f@ -L! --after-context= --before-context= \
         --binary --block-buffered --byte-offset --case-sensitive --color= --colors= --column \
         --context= --context-separator= --count --count-matches --crlf --debug --dfa-size-limit= \
         --encoding= --engine= --field-context-separator= --field-match-separator= --file@ --files \
         --files-with-matches --files-without-match --fixed-strings --follow! --glob= \
         --glob-case-insensitive --heading --hidden --iglob= --ignore-case --ignore-file@ \
         --ignore-file-case-insensitive --include-zero --invert-match --json --line-buffered \
         --line-number --line-regexp --max-columns= --max-columns-preview --max-count= --max-depth= \
         --max-filesize= --mmap --multiline --multiline-dotall --no-column --no-config \
         --no-context-separator --no-filename --no-follow --no-heading --no-hidden --no-ignore \
         --no-ignore-dot --no-ignore-exclude --no-ignore-files --no-ignore-global \
         --no-ignore-messages --no-ignore-parent --no-ignore-vcs --no-line-number --no-messages \
         --no-mmap --no-pre --no-require-git --no-search-zip --no-stats --no-trim --no-unicode \
         --null --null-data --one-file-system --only-matching --passthru --path-separator= --pcre2 \
         --pcre2-version --pretty --quiet --regex-size-limit= --regexp= --replace= --smart-case --sort= --sort-files --sortr= \
         --stats --stop-on-nonmatch --text --threads= --trim --type= --type-add= --type-clear= \
         --type-list --type-not= --unrestricted --vimgrep --with-filename --word-regexp",
    ),
    (
        "fd fdfind",
        Pattern(&[]),
        "-01aFgHhiIpqsuV -cdeEjoSt= -L! --absolute-path --and= --case-sensitive \
         --change-newer-than= --change-older-than= --changed-after= --changed-before= \
         --changed-within= --color= --exact-depth= --exclude= --extension= --fixed-strings \
         --follow! --format= --full-path --glob \
         --hidden --ignore-case --ignore-file@ --max-depth= --max-results= --min-depth= \
         --newer= --no-follow --no-global-ignore-file --no-hidden --no-ignore --no-ignore-parent \
         --no-ignore-vcs --no-require-git --older= --one-file-system --owner= --path-separator= --print0 \
         --prune --quiet --regex --relative-path --search-path@ --show-errors --size= \
         --strip-cwd-prefix? --threads= --type= --unrestricted",
    ),
    (
        "jq",
        Pattern(&[]),
        "-acCejMnrRsS --arg== --argjson== --args --ascii-output --color-output --compact-output \
         --exit-status --indent= --join-output --jsonargs --monochrome-output --null-input \
         --raw-input --raw-output --raw-output0 --rawfile=@ --seq --slurp --slurpfile=@ \
         --sort-keys --stream --stream-errors --tab --unbuffered",
    ),
];

/// The same for programs whose options are whole words, also with one dash.
const WITH_WORDS: &[(&str, Takes, &str)] = &[
    (
        "find",
        Files,
        "-a -amin= -and -anewer@ -atime= -cmin= -cnewer@ -ctime= -d -daystart -depth -E -empty \
         -executable -f@ -false -follow! -fstype= -gid= -group= -H -ignore_readdir_race -ilname= \
         -iname= -inum= -ipath= -iregex= -iwholename= -L! -links= -lname= -ls -maxdepth= \
         -mindepth= -mmin= -mount -mtime= -name= -newer@ -newerat= -newerBt= -newerct= -newermt= \
         -nogroup -noleaf -not -nouser -nowarn -o -or -P -path= -perm= -print -print0 -printf= \
         -prune -quit -readable -regex= -regextype= -s -samefile@ -size= -true -type= -uid= -used= \
         -user= -warn -wholename= -writable -X -x -xdev -xtype=",
    ),
    (
        "xxd",
        OneFile,
        "-a -autoskip -b -bits -C -c= -cols= -d -E -e -g= -i -include -l= -len= -o= -p \
         -plain -postscript -ps -s= -seek= -u",
    ),
];

/// Programs that say which version they are, and the files that make them start another version.
const VERSIONS: &[(&str, &str, &[&str])] = &[
    ("node npm bun ruby php docker", "--version -v", &[]),
    ("python python3 deno pip pip3 uv", "--version -V", &[]),
    ("java", "--version -version", &[]),
    ("gcc g++ clang make cmake gh", "--version", &[]),
    ("cargo rustc rustup", "--version -V", &["rust-toolchain", "rust-toolchain.toml"]),
    ("go", "version", &["go.mod", "go.work"]),
];

/// Programs that only print their arguments, whatever these are.
const PRINTERS: &[&str] = &["echo", "printf", ":", "true", "false", "exit"];

const DIFFS: &str = "-# -abcDmpRrstuwWz -BCMX? -U? -GIlS= --abbrev? --anchored= --base --binary \
     --break-rewrites? --cached --cc --check --color? --color-moved? --color-moved-ws= \
     --color-words? --combined-all-paths --compact-summary --cumulative --default-prefix \
     --diff-algorithm= --diff-filter= --dirstat? --dirstat-by-file? --dst-prefix= --exit-code \
     --find-copies? --find-copies-harder --find-object= --find-renames? --full-index \
     --function-context --histogram --ignore-all-space --ignore-blank-lines --ignore-cr-at-eol \
     --ignore-matching-lines= --ignore-space-at-eol --ignore-space-change --ignore-submodules? \
     --indent-heuristic --inter-hunk-context= --irreversible-delete --ita-invisible-in-index \
     --ita-visible-in-index --line-prefix= --merge-base --minimal --name-only --name-status \
     --no-color --no-color-moved --no-color-moved-ws --no-ext-diff --no-indent-heuristic \
     --no-index --no-patch --no-prefix --no-relative --no-rename-empty --no-renames --no-textconv \
     --numstat --ours --output-indicator-context= --output-indicator-new= --output-indicator-old= \
     --patch --patch-with-raw --patch-with-stat --patience --pickaxe-all --pickaxe-regex --quiet \
     --raw --relative? --rename-empty --rotate-to= --shortstat --skip-to= --src-prefix= --staged \
     --stat? --stat-count= --stat-graph-width= --stat-name-width= --stat-width= --submodule? \
     --summary --text --theirs --unified? --word-diff? --word-diff-regex= --ws-error-highlight=";

const COMMITS: &str = "-# -EFgiP -Ln= --after= --all --all-match --alternate-refs --ancestry-path? \
     --author= --author-date-order --basic-regexp --before= --bisect --boundary --branches? \
     --cherry --cherry-mark --cherry-pick --children --committer= --date= --date-order --dense \
     --do-walk --exclude= --exclude-first-parent-only --exclude-hidden= --extended-regexp \
     --first-parent --fixed-strings --full-history --glob= --graph --grep= --grep-reflog= \
     --ignore-missing --invert-grep --left-only --left-right --max-count= --max-parents= --merge \
     --merges --min-parents= --no-graph --no-max-parents --no-merges --no-min-parents --no-walk? \
     --not --parents --perl-regexp --reflog --regexp-ignore-case --remotes? --remove-empty \
     --reverse --right-only --show-linear-break? --show-pulls --simplify-by-decoration \
     --simplify-merges --since= --since-as-filter= --single-worktree --skip= --sparse --stdin \
     --tags? --topo-order --until= --walk-reflogs";

const PRETTY: &str = "--abbrev-commit --clear-decorations --dd --decorate? --decorate-refs= \
     --decorate-refs-exclude= --encoding= --expand-tabs? --follow --format= --full-diff --log-size \
     --mailmap --no-abbrev-commit --no-decorate --no-diff-merges --no-expand-tabs --no-mailmap \
     --no-notes --no-standard-notes --no-use-mailmap --notes? --oneline --pretty? --relative-date \
     --root --show-notes? --show-notes-by-default --source --standard-notes --use-mailmap";

/// What branches, tags and other names have in common.
const NAMES: &str = "--color? --column? --contains? --format= --ignore-case --merged? --no-color \
     --no-column --no-contains? --no-merged? --omit-empty --points-at= --sort=";

/// Subcommands of git with their options.
const GIT: &[(&str, Takes, &[&str])] = &[
    (
        "status",
        Files,
        &["-bsvz -u? --ahead-behind --branch --column? --find-renames? --ignore-submodules? \
           --ignored? --long --no-ahead-behind --no-column --no-renames --porcelain? --renames \
           --short --show-stash --untracked-files? --verbose"],
    ),
    ("diff diff-files diff-index", Files, &[DIFFS]),
    ("diff-tree", Files, &[DIFFS, PRETTY, "-v --always --no-commit-id --stdin"]),
    ("log show", Files, &[DIFFS, COMMITS, PRETTY]),
    (
        "shortlog",
        Files,
        &["-cens -w? --committer --email --format? --group= --numbered --summary", COMMITS],
    ),
    (
        "rev-list",
        Files,
        &["--count --disk-usage? --header --objects --quiet --timestamp", COMMITS, PRETTY],
    ),
    (
        "blame",
        Files,
        &["-bcefhklnpstw -CM? -L= -S@ --abbrev= --color-by-age --color-lines --contents@ --date= \
           --encoding= --first-parent --ignore-rev= --ignore-revs-file@ --incremental \
           --line-porcelain --minimal --no-progress --porcelain --progress --reverse --root \
           --score-debug --show-email --show-name --show-number --show-stats --since="],
    ),
    (
        "describe",
        Files,
        &["--abbrev? --all --always --broken? --candidates= --contains --debug --dirty? \
           --exact-match --exclude= --first-parent --long --match= --tags"],
    ),
    (
        "rev-parse",
        Files,
        &["-q --abbrev-ref? --absolute-git-dir --after= --all --before= --branches? --default= \
           --disambiguate= --exclude= --flags --git-common-dir --git-dir --git-path= --glob= \
           --is-bare-repository --is-inside-git-dir --is-inside-work-tree --is-shallow-repository \
           --local-env-vars --no-flags --no-revs --not --path-format= --quiet --remotes? \
           --revs-only --short? --show-cdup --show-object-format? --show-prefix --show-ref-format \
           --show-superproject-working-tree --show-toplevel --since= --symbolic \
           --symbolic-full-name --tags? --until= --verify"],
    ),
    (
        "ls-files",
        Files,
        &["-cdfikmostuvz -x= -X@ --abbrev? --cached --debug --deduplicate --deleted --directory \
           --eol --error-unmatch --exclude= --exclude-from@ --exclude-per-directory= \
           --exclude-standard --format= --full-name --ignored --killed --modified \
           --no-empty-directory --others --recurse-submodules --resolve-undo --sparse --stage \
           --unmerged --with-tree="],
    ),
    (
        "ls-tree",
        Files,
        &["-dlrtz --abbrev? --format= --full-name --full-tree --long --name-only --name-status \
           --object-only"],
    ),
    (
        "cat-file",
        Files,
        &[
            "-epstzZ --batch? --batch-all-objects --batch-check? --batch-command? --buffer --filter= \
           --follow-symlinks --mailmap --no-filter --no-mailmap --no-use-mailmap --path= \
           --unordered --use-mailmap",
        ],
    ),
    (
        "name-rev",
        Files,
        &["--all --always --annotate-stdin --exclude= --name-only --no-undefined --refs= --stdin \
           --tags"],
    ),
    ("merge-base", Files, &["-a --all --fork-point --independent --is-ancestor --octopus"]),
    (
        "for-each-ref",
        Files,
        &[
            "-ps --count= --exclude= --include-root-refs --perl --python --shell --stdin --tcl",
            NAMES,
        ],
    ),
    (
        "show-ref",
        Files,
        &["-dqs --abbrev? --branches --dereference --exclude-existing? --exists --hash? --head \
           --heads --quiet --tags --verify"],
    ),
    (
        "grep",
        GREP,
        &["-# -abcEFGhHiIlLnopPqrvwWz -ABCem= -f@ --after-context= --all-match --and \
           --basic-regexp --before-context= --break --cached --color? --column --context= --count \
           --exclude-standard --extended-regexp --files-with-matches --files-without-match \
           --fixed-strings --full-name --function-context --heading --ignore-case --invert-match \
           --line-number --max-count= --max-depth= --name-only --no-color --no-exclude-standard \
           --no-index --no-recursive --no-textconv --not --null --only-matching --or --perl-regexp \
           --quiet --recurse-submodules --recursive --show-function --text --threads= --untracked \
           --word-regexp"],
    ),
    ("check-ignore", Files, &["-nqvz --no-index --non-matching --quiet --stdin --verbose"]),
    ("count-objects", Files, &["-Hv --human-readable --verbose"]),
    ("cherry", Files, &["-v --abbrev?"]),
    ("version --version", Files, &["--build-options"]),
    // For these, the options and arguments also have to fit together.
    (
        "branch",
        Files,
        &["-ailrv --abbrev? --all --list --no-abbrev --remotes --show-current --verbose", NAMES],
    ),
    ("tag", Files, &["-il -n? --list", NAMES]),
    ("remote", Files, &["-v --all --push --verbose"]),
    ("stash", Files, &["-u --include-untracked --only-untracked", DIFFS, COMMITS, PRETTY]),
    ("worktree", Files, &["-vz --porcelain --verbose"]),
    ("submodule", Files, &["-q --cached --quiet --recursive"]),
    ("reflog", Files, &[DIFFS, COMMITS, PRETTY]),
    ("symbolic-ref", Files, &["-q --no-recurse --quiet --recurse --short"]),
    (
        "config",
        Files,
        &["-lz -f@ --all --blob= --bool --bool-or-int --default= --expiry-date --file@ --get \
           --get-all --get-regexp --get-urlmatch --global --int --list --local \
           --name-only --no-includes --no-type --null --path --regexp --show-names --show-origin \
           --show-scope --system --type= --url= --value= --worktree"],
    ),
];

/// Says what a command looks at, or `None` if it could do more than that.
pub fn check(command: &Command) -> Option<Reads> {
    if !command.env_is_safe() || command.words.iter().any(|word| word.braces) {
        return None;
    }
    let command = command.unwrapped();
    let (program, args) = command.words.split_first()?;
    // A path to a program could be anything, whatever its name.
    if !program.is_fixed() || program.contains(['/', '\\']) {
        return None;
    }
    // Who sets a variable in the same line can put options into it. In quotes, `echo` prints it.
    if command.rigged && (!PRINTERS.contains(&&**program) || args.iter().any(|word| word.splits)) {
        return None;
    }
    let mut reads = match &**program {
        "git" => git(args),
        "test" | "[" => test(program, args),
        "printf" => printf(args),
        "sed" => sed(args),
        _ => version(program, args).or_else(|| listed(program, args)),
    }?;
    for word in &command.reads {
        reads.add(word, word);
    }
    // The shell looks for these files, whatever the program takes the words for. If they are in the
    // place of an option or of its value, what comes after the first of them is something else.
    for word in args.iter().filter(|word| word.pattern) {
        reads.add(word, word);
    }
    let mut could_be_options = args.iter().take_while(|word| &***word != "--");
    reads.takes_options = !PRINTERS.contains(&&**program)
        && could_be_options.any(|word| word.pattern && word.starts_with(['*', '?', '[']));
    reads.secret = secret(program, args, &command);
    Some(reads)
}

/// A variable that a command can show and whose name sounds like a secret. In an error, a command
/// also shows what it only wanted to use.
fn secret(program: &str, args: &[Word], command: &Command) -> Option<String> {
    // This only says whether there is one. With more arguments, an error can show it.
    let is_empty = |args: &[Word]| matches!(args, [test, _] if matches!(&**test, "-n" | "-z"));
    let conditions = match args {
        [args @ .., last] if program == "[" && *last == "]" => args,
        args => args,
    };
    if matches!(program, "test" | "[") && is_empty(conditions) {
        return None;
    }
    let mut names: Vec<&String> = command.variables.iter().collect();
    if program == "printenv" {
        names.extend(args.iter().map(|word| &word.text));
    }
    names.into_iter().find(|name| sounds_secret(name)).cloned()
}

fn sounds_secret(name: &str) -> bool {
    const ANYWHERE: &[&str] = &[
        "ACCESS_KEY",
        "APIKEY",
        "API_KEY",
        "CREDENTIAL",
        "PASSPHRASE",
        "PASSW",
        "SECRET",
        "TOKEN",
    ];
    const AT_THE_END: &[&str] =
        &["AUTH", "COOKIE", "DSN", "KEY", "KEYS", "PASS", "PAT", "_PWD", "SK"];
    let name = name.to_ascii_uppercase();
    let ends_with = |end: &str| {
        name.strip_suffix(end).is_some_and(|before| {
            before.is_empty() || before.ends_with('_') || end.starts_with('_')
        })
    };
    ANYWHERE.iter().any(|word| name.contains(word)) || AT_THE_END.iter().any(|end| ends_with(end))
}

/// Whether there are harmless ways to use the program, so that others are worth a closer look.
pub fn knows(command: &Command) -> bool {
    let Some((program, args)) = command.words.split_first() else { return false };
    let is_in = |names: &str, name: &str| names.split(' ').any(|known| known == name);
    match &**program {
        "git" => args.first().is_some_and(|name| GIT.iter().any(|(names, ..)| is_in(names, name))),
        "test" | "[" | "printf" | "sed" => true,
        name => PROGRAMS.iter().chain(WITH_WORDS).any(|(names, ..)| is_in(names, name)),
    }
}

impl Reads {
    fn only_prints() -> Self {
        Self { only_prints: true, ..Self::default() }
    }

    /// Adds a file: a word, or the part of it behind an option.
    fn add(&mut self, word: &Word, path: &str) {
        if word.open {
            self.unknown.get_or_insert_with(|| path.to_owned());
        } else if !matches!(path, "" | "-" | "/dev/null" | "/dev/stdin" | "NUL" | "nul") {
            self.paths.push(path.to_owned());
        }
        self.only_prints = false;
    }
}

/// What an option got that is no file.
#[derive(Debug, Clone, Copy)]
struct Text<'a> {
    option: &'a str,
    /// The word that it is in.
    word: &'a Word,
    text: &'a str,
}

/// The arguments of a command, by what they are.
#[derive(Debug, Default)]
struct Args<'a> {
    /// Everything that is no option.
    operands: Vec<&'a Word>,
    /// Files behind options, and the words that they are in.
    files: Vec<(&'a Word, &'a str)>,
    /// Other values of options.
    texts: Vec<Text<'a>>,
    /// The options as they are listed.
    options: Vec<&'a str>,
    /// One of the operands starts with a variable, so it could also be an option.
    is_unclear: bool,
    follows_links: bool,
}

/// How a program reads its arguments.
#[derive(Clone, Copy, PartialEq)]
enum Style {
    /// `-abc` are three options.
    Letters,
    /// `-abc` is one option.
    Words,
}

impl<'a> Args<'a> {
    /// Sorts the arguments. `None` if one of them is not known.
    fn sort(args: &'a [Word], takes: Takes, tables: &[&str], style: Style) -> Option<Self> {
        let mut found = Self::default();
        let mut rest = args.iter();
        let mut are_over = false;
        while let Some(word) = rest.next() {
            // This one stands for any number of words.
            if word.splits {
                return None;
            }
            if are_over || !word.starts_with('-') || &**word == "-" {
                found.is_unclear |= !are_over && word.open && word.starts_with('$');
                found.operands.push(word);
                continue;
            }
            // Behind a file, some systems take options for more files.
            if takes == OneFile && !found.operands.is_empty() {
                return None;
            }
            if style == Style::Words {
                let (name, value) = match signs(tables, word) {
                    Some(_) => (&**word, None),
                    // As in `-c16`.
                    None => {
                        let (name, value) = word.split_at(word.find(|c: char| c.is_ascii_digit())?);
                        (name, Some(value))
                    }
                };
                found.take(word, name, value, signs(tables, name)?, &mut rest)?;
            } else if &**word == "--" {
                are_over = true;
            } else if word.starts_with("--") {
                let (name, value) = match word.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (&**word, None),
                };
                found.take(word, name, value, signs(tables, name)?, &mut rest)?;
            } else {
                for (at, letter) in word.char_indices().skip(1) {
                    let (name, value) = word[at..].split_at(letter.len_utf8());
                    let signs = signs(tables, name)?;
                    let is_last = !matches!(signs, "" | "!");
                    let value = Some(value).filter(|value| is_last && !value.is_empty());
                    found.take(word, name, value, signs, &mut rest)?;
                    if is_last {
                        break;
                    }
                }
            }
        }
        Some(found)
    }

    /// Adds an option with what follows it.
    fn take(
        &mut self,
        word: &'a Word,
        name: &'a str,
        mut value: Option<&'a str>,
        signs: &str,
        rest: &mut std::slice::Iter<'a, Word>,
    ) -> Option<()> {
        self.options.push(name);
        for sign in signs.chars() {
            let is_file = match sign {
                '!' => {
                    self.follows_links = true;
                    continue;
                }
                '?' => {
                    let text = value.take().map(|text| Text { option: name, word, text });
                    self.texts.extend(text);
                    continue;
                }
                sign => sign == '@',
            };
            let (word, value) = match value.take() {
                Some(value) => (word, value),
                None => {
                    let next = rest.next().filter(|next| !next.splits)?;
                    // Where options end with the first file, this is one more file.
                    if !is_file && !self.operands.is_empty() {
                        self.files.push((next, next));
                    }
                    (next, &**next)
                }
            };
            if is_file {
                self.files.push((word, value));
            } else {
                self.texts.push(Text { option: name, word, text: value });
            }
        }
        // What is left belongs to an option that takes none.
        value.is_none().then_some(())
    }

    fn has(&self, options: &[&str]) -> bool {
        self.options.iter().any(|option| options.contains(option))
    }

    /// What the program reads. `None` if a text could also be an option. For a file that makes no
    /// difference: nobody knows which one it is.
    fn reads(self, takes: Takes) -> Option<Reads> {
        if self.is_unclear && takes != Files {
            return None;
        }
        let mut reads = Reads {
            only_prints: takes == Texts,
            follows_links: self.follows_links,
            ..Reads::default()
        };
        let skip = match takes {
            Texts => self.operands.len(),
            Pattern(options) if !self.has(options) => 1,
            _ => 0,
        };
        for (word, path) in self.files {
            reads.add(word, path);
        }
        for word in self.operands.into_iter().skip(skip) {
            reads.add(word, word);
        }
        Some(reads)
    }
}

/// The signs behind an option in the tables, or `None` if it is not there.
fn signs<'t>(tables: &[&'t str], option: &str) -> Option<&'t str> {
    let is_number = option.len() == 1 && option.starts_with(|c: char| c.is_ascii_digit());
    tables.iter().flat_map(|table| table.split_ascii_whitespace()).find_map(|entry| {
        let name = entry.trim_end_matches(['=', '@', '?', '!']);
        let is_it = match name.strip_prefix('-').filter(|name| !name.starts_with('-')) {
            Some(letters) if !option.starts_with('-') => {
                letters.contains(option) || (is_number && letters == "#")
            }
            _ => name == option,
        };
        is_it.then(|| &entry[name.len()..])
    })
}

fn version(program: &str, args: &[Word]) -> Option<Reads> {
    let (_, options, versions) =
        VERSIONS.iter().find(|(names, ..)| names.split(' ').any(|name| name == program))?;
    let [option] = args else { return None };
    let is_known = option.is_fixed() && options.split(' ').any(|known| known == &**option);
    is_known.then(|| Reads { versions, ..Reads::only_prints() })
}

fn listed(program: &str, args: &[Word]) -> Option<Reads> {
    let is_it = |(names, ..): &&(&str, Takes, &str)| names.split(' ').any(|name| name == program);
    let (style, (_, takes, options)) = match PROGRAMS.iter().find(is_it) {
        Some(entry) => (Style::Letters, entry),
        None => (Style::Words, WITH_WORDS.iter().find(is_it)?),
    };
    if *options == "*" {
        return Some(Reads::only_prints());
    }
    let args = Args::sort(args, *takes, &[options, "--help --version"], style)?;
    let is_fine = match program {
        "command" => args.has(&["v", "V"]),
        // One of them would be another name for the computer, or a file to look into.
        "hostname" | "uptime" => args.operands.is_empty(),
        "printenv" => !args.operands.is_empty() && args.operands.iter().all(|word| word.is_fixed()),
        // Without a `+`, it sets the clock.
        "date" => {
            args.operands.len() <= 1 && args.operands.iter().all(|word| word.starts_with('+'))
        }
        "uniq" | "xxd" => {
            args.operands.len() <= 1 && !args.operands.iter().any(|word| word.pattern)
        }
        // It reads more arguments from a file like `@list`.
        "strings" => !args.operands.iter().any(|word| {
            word.starts_with('@') || (word.pattern && word.starts_with(['*', '?', '[']))
        }),
        // In `-Po x y`, its letters take their values from the next words, one after the other.
        "tree" => args.texts.iter().all(|value| {
            value.option.starts_with("--")
                || value.text.len() == value.word.len()
                || value.text.chars().all(|c| c.is_ascii_digit())
        }),
        "ps" => ps_is_harmless(&args),
        "jq" => args.operands.first().is_none_or(|filter| jq_is_harmless(filter)),
        _ => true,
    };
    // It also looks at the links in two folders.
    let follows = program == "diff" && !args.has(&["--no-dereference"]);
    let mut reads = args.reads(*takes).filter(|_| is_fine)?;
    reads.follows_links |= follows;
    Some(reads)
}

/// The variables of all processes can have secrets. A format can name them, and in the old style,
/// without a dash, `e` prints them. The `ps` of Linux reads a line again in that style if anything
/// on it does not make sense otherwise. So `-e` for all processes may only stand with options that
/// always fit: `-ex` prints the variables, and so does `-u lee` if there is no such user.
fn ps_is_harmless(args: &Args) -> bool {
    let is_format =
        |word: &Word, text: &str| word.is_fixed() && !text.to_ascii_lowercase().contains("env");
    if !args.texts.iter().all(|value| is_format(value.word, value.text)) {
        return false;
    }
    let (formats, names): (Vec<&Text>, Vec<&Text>) =
        args.texts.iter().partition(|value| matches!(value.option, "o" | "O" | "--format"));
    if args.has(&["e"]) {
        let fitting = if formats.is_empty() { "AacdeFfHjLlwy" } else { "AadeHLowy" };
        let fits = |option: &&str| option.starts_with("--") || fitting.contains(*option);
        return args.operands.is_empty() && args.options.iter().all(fits);
    }
    // `node` is no such name, because its `o` ends in an error first.
    let is_old_e = |text: &str| {
        let flags = text.trim_start_matches(|c: char| "aACcfghHjlLmnrsSTuvVwWxXZ".contains(c));
        flags.starts_with('e')
    };
    if names.iter().any(|value| !value.option.starts_with("--") && is_old_e(value.text)) {
        return false;
    }
    let mut operands = args.operands.iter();
    while let Some(word) = operands.next() {
        let is_old = word.chars().all(|c| c.is_ascii_digit() || "acfgjlmrSTuvwxXo".contains(c));
        let has_format =
            !word.contains('o') || operands.next().is_some_and(|word| is_format(word, word));
        if !is_old || !has_format {
            return false;
        }
    }
    true
}

/// A filter can load more files, and it can print all variables.
fn jq_is_harmless(filter: &Word) -> bool {
    if !filter.is_fixed() {
        return false;
    }
    let is_letter = |c: char| c.is_ascii_alphanumeric() || c == '_';
    ["import", "include", "modulemeta", "env", "ENV"].iter().all(|word| {
        filter.match_indices(word).all(|(at, _)| {
            let before = filter[..at].chars().next_back();
            let after = filter[at + word.len()..].chars().next();
            // `.env` and `"env"` are only names.
            before.is_some_and(|c| is_letter(c) || matches!(c, '.' | '"'))
                || after.is_some_and(is_letter)
        })
    })
}

/// `-v` sets a variable, for example `PATH`, and so does `%n`.
fn printf(args: &[Word]) -> Option<Reads> {
    let is_end = |word: &Word| &**word == "--";
    let format = args.iter().find(|word| !is_end(word))?;
    let mut rest = &**format;
    let mut counts = false;
    while let Some((_, directive)) = rest.split_once('%') {
        let directive = directive
            .trim_start_matches(|c: char| c.is_ascii_digit() || "#+- '.*hlLjztq".contains(c));
        counts |= directive.starts_with('n');
        rest = directive.strip_prefix('%').unwrap_or(directive);
    }
    let is_fine = format.is_fixed() && !format.starts_with('-') && !counts;
    is_fine.then(Reads::only_prints)
}

/// `-v` is not among these: it evaluates the index of an array, which can hold a command. So a
/// variable may only stand where it cannot be an operator.
fn test(program: &str, args: &[Word]) -> Option<Reads> {
    const FILES: &[&str] = &[
        "-b", "-c", "-d", "-e", "-f", "-g", "-G", "-h", "-k", "-L", "-N", "-O", "-p", "-r", "-s",
        "-S", "-u", "-w", "-x",
    ];
    const TWO_FILES: &[&str] = &["-ef", "-nt", "-ot"];
    const TEXTS: &[&str] = &["-n", "-t", "-z"];
    const TWO_TEXTS: &[&str] =
        &["=", "==", "!=", "<", ">", "-eq", "-ge", "-gt", "-le", "-lt", "-ne"];
    let args = match args.split_last() {
        Some((last, args)) if program == "[" => (*last == "]").then_some(args)?,
        _ => args,
    };
    let mut reads = Reads::only_prints();
    for (at, word) in args.iter().enumerate() {
        let is_number = word.len() > 1 && word[1..].chars().all(|c| c.is_ascii_digit());
        let is_known = !word.starts_with('-')
            || is_number
            || matches!(&**word, "-" | "-a" | "-o")
            || [FILES, TWO_FILES, TEXTS, TWO_TEXTS].iter().any(|known| known.contains(&&**word));
        if !is_known {
            return None;
        }
        let before = at.checked_sub(1).map_or("", |before| &*args[before]);
        let after = args.get(at + 1).map_or("", |after| &**after);
        let is_operand = args.len() == 1
            || [FILES, TWO_FILES, TEXTS, TWO_TEXTS].iter().any(|known| known.contains(&before))
            || [TWO_FILES, TWO_TEXTS].iter().any(|known| known.contains(&after));
        if word.splits || (word.open && !is_operand) {
            return None;
        }
        // At the start of a condition, `-a` looks for a file.
        let is_start = at < 2 || matches!(&*args[at - 2], "!" | "(" | "-a" | "-o");
        if FILES.contains(&before)
            || (before == "-a" && is_start)
            || TWO_FILES.contains(&before)
            || TWO_FILES.contains(&after)
        {
            reads.add(word, word);
        }
    }
    Some(reads)
}

/// Only what prints or leaves out lines. Other commands of sed write files and run programs.
fn sed(args: &[Word]) -> Option<Reads> {
    const SCRIPT: Takes = Pattern(&["e", "--expression"]);
    let options = "-Enrsz -e= --expression= --help --null-data --quiet --regexp-extended --separate \
                   --silent --version";
    let args = Args::sort(args, SCRIPT, &[options], Style::Letters)?;
    let first = args.operands.first().map(|word| Text { option: "", word, text: word });
    let scripts = if args.texts.is_empty() { first.as_slice() } else { &args.texts };
    let is_fine = scripts.iter().all(|script| {
        script.word.is_fixed() && script.text.split([';', '\n']).all(sed_only_prints)
    });
    args.reads(SCRIPT).filter(|_| is_fine)
}

/// Whether a command of sed is one of `p`, `d`, `q` and `=`, for example `1,/end/p`.
fn sed_only_prints(command: &str) -> bool {
    let mut rest = command.trim();
    if let Some(after) = sed_address(rest) {
        rest = after.trim_start();
        if let Some(second) = rest.strip_prefix(',') {
            let Some(after) = sed_address(second.trim_start()) else { return false };
            rest = after.trim_start();
        }
    }
    matches!(rest.trim_start_matches('!').trim_start(), "" | "p" | "d" | "q" | "=")
}

/// What comes after a line number, `$` or `/pattern/`.
fn sed_address(text: &str) -> Option<&str> {
    let digits = text.strip_prefix(['+', '~']).unwrap_or(text);
    let after = digits.trim_start_matches(|c: char| c.is_ascii_digit());
    if after.len() < digits.len() {
        return Some(after);
    }
    if let Some(after) = text.strip_prefix('$') {
        return Some(after);
    }
    let pattern = text.strip_prefix('/')?;
    let mut escaped = false;
    let end = pattern.find(|c: char| {
        let ends = c == '/' && !escaped;
        escaped = c == '\\' && !escaped;
        ends
    })?;
    // Systems disagree on where it ends if there is a slash in brackets.
    let is_whole = pattern[..end].matches('[').count() <= pattern[..end].matches(']').count();
    is_whole.then(|| pattern[end + 1..].trim_start_matches('I'))
}

fn git(args: &[Word]) -> Option<Reads> {
    let (folders, start) = git_options(args);
    // Other options, such as `-c`, can make it run programs.
    let is_harmless = |option: &Word| {
        matches!(
            &**option,
            "-C" | "-P" | "--no-pager" | "--no-optional-locks" | "--literal-pathspecs"
        ) || folders.iter().any(|folder| std::ptr::eq(*folder, option))
    };
    let (options, rest) = args.split_at(start);
    let (subcommand, rest) = match (options, rest) {
        ([.., last], []) if &**last == "--version" => (last, rest),
        (_, []) => return None,
        (_, [subcommand, rest @ ..]) => (subcommand, rest),
    };
    if !subcommand.is_fixed()
        || !options.iter().all(|option| std::ptr::eq(option, subcommand) || is_harmless(option))
    {
        return None;
    }
    let is_it =
        |(names, ..): &&(&str, Takes, &[&str])| names.split(' ').any(|name| name == &**subcommand);
    let (_, takes, tables) = GIT.iter().find(is_it)?;
    let args = Args::sort(rest, *takes, tables, Style::Letters)?;
    // To say whether a signature is good, git starts gpg.
    let asks_gpg = |text: &str| text.contains("%G") || text.contains("(signature");
    if !git_fits(subcommand, rest, &args) || args.texts.iter().any(|value| asks_gpg(value.text)) {
        return None;
    }
    let mut reads = args.reads(*takes)?;
    for folder in folders {
        if folder.is_fixed() {
            reads.folders.push(folder.text.clone());
        } else {
            reads.unknown.get_or_insert_with(|| folder.text.clone());
        }
    }
    Some(reads)
}

/// Many subcommands read or write depending on their arguments.
fn git_fits(subcommand: &str, rest: &[Word], args: &Args) -> bool {
    let first = rest.first().map_or("", |word| &**word);
    let names = &args.operands;
    let picks = ["--contains", "--no-contains", "--merged", "--no-merged", "--points-at", "--list"];
    match subcommand {
        // With a name alone, they create something.
        "branch" => names.is_empty() || args.has(&picks),
        "tag" => names.is_empty() || args.has(&picks) || args.has(&["l"]),
        "remote" => names.is_empty() || first == "get-url",
        "stash" => matches!(first, "list" | "show"),
        "worktree" => first == "list",
        "submodule" => first == "status",
        "reflog" => {
            let is_place = |word: &&Word| &***word == "HEAD" || word.contains(['/', '@']);
            first == "show" || names.iter().all(is_place)
        }
        "symbolic-ref" => names.len() <= 1,
        "config" => {
            let reads = ["--get", "--get-all", "--get-regexp", "--get-urlmatch", "--list", "l"];
            let is_verb = matches!(first, "get" | "list");
            // Behind the name, git takes everything for a new value, also what looks like an option.
            let name = names.get(usize::from(is_verb));
            let mut behind =
                rest.iter().skip_while(|word| name.is_some_and(|name| !std::ptr::eq(*name, *word)));
            (name.is_none() || !behind.any(|word| word.starts_with('-')))
                && (args.has(&reads)
                    || is_verb
                    // A name alone asks for the value, but `edit` opens an editor.
                    || matches!(names[..], [name] if name.contains('.')))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permissions::shell::Script;

    /// What the commands of a line look at, if all of them are harmless.
    fn all(text: &str) -> Option<Vec<Reads>> {
        let script = Script::parse(text);
        let is_fine = !script.opaque && script.commands.iter().all(|c| c.writes.is_empty());
        let all: Option<Vec<Reads>> = script.commands.iter().map(check).collect();
        all.filter(|_| is_fine)
    }

    /// The paths that a harmless line names. `?` is one that nobody knows.
    fn reads(text: &str) -> Option<Vec<String>> {
        let mut paths = Vec::new();
        for reads in all(text)? {
            paths.extend(reads.paths);
            paths.extend(reads.unknown.map(|word| format!("? {word}")));
        }
        Some(paths)
    }

    #[test]
    fn everyday_commands_are_harmless() {
        for text in [
            "ls -la",
            "ls -1 --color=never src",
            "ls *.rs src/*",
            "cat a.txt | grep -n foo | head -5",
            "head -n 20 a; tail -20 a; tail -n +5 a",
            "wc -l *.md",
            "sort -t, -k2,2n a | uniq -c | sort -rn",
            "sort *.txt",
            "sort -u a",
            "cut -d: -f1 a",
            "diff -u a b",
            "diff -r --brief a b",
            "tree -L 2 -I node_modules",
            "tree -aL2 -P '*.rs'",
            "du -sh * | sort -h",
            "du -d 1 -h",
            "stat -c %s a",
            "file --mime-type a",
            "xxd -l 32 a; xxd -c16 -s 0x10 a; od -A x -t x1z a; hexdump -C a",
            "grep -rn 'fn main' src --include='*.rs' -A 3",
            "grep \"foo$\" a",
            "grep -E -o '[a-z]+' a",
            "grep -C 3 foo a",
            "grep -C3 foo a",
            "rg --pretty x",
            "rg -n -g '!target' -t rust foo src",
            "rg foo *.md",
            "fd -e rs -t f main src",
            "find . -name '*.rs' -not -path './target/*' -type f",
            "find . -name *.rs",
            "find . \\( -name a -o -name b \\) -print",
            "find . -maxdepth 2 -mtime -1 | head",
            "find src/* -name 'x'",
            "find . -name '*.{rs,toml}'",
            "sed -n '10,20p' a.rs",
            "sed -n '5p;10,$p' a",
            "sed -n '/fn main/,/^}/p' a.rs",
            "sed '1,3d' a",
            "sed -n -e 1p -e '/x[a-z]*y/p' a",
            "jq -r '.scripts | keys[]' package.json",
            "jq '.env, .[\"env\"]' a",
            "date +%Y; date -u +%s; date -d yesterday +%F",
            "ps aux",
            "ps -ef",
            "ps -efww --forest",
            "ps -eo pid,etime,args --sort=-etime",
            "ps -axo pid,command",
            "ps -u root -o pid,etime; ps -C node; ps -f -p 1,2",
            "ps -o pid,args -p 1",
            "timeout 5 ls",
            "time -p ls",
            "NO_COLOR=1 ls 2>/dev/null",
            "node --version; node -v; npm --version; python3 -V; java -version; cargo --version",
            "which node; type ls; command -v git",
            "printenv PATH",
            "hostname; uptime -p; whoami",
            "echo $HOME ${USER} \"$X\" *",
            "printf '%s\\n' \"$HOME\" 100%% | cat",
            "[ -n \"$CI\" ] && echo yes",
            "[ \"$CI\" ] || [ \"$A\" = \"$B\" -o \"$#\" -gt 1 ]",
            "test -f a -a ! -d b || echo no",
            "[ 1 -gt -1 ]",
            "true; false; exit 1",
            "CI=1 echo \"$CI $HOME\"",
            "ls >&2",
        ] {
            assert!(all(text).is_some(), "{text}");
        }
    }

    #[test]
    fn notices_secrets_in_variables() {
        let secret = |text: &str| all(text).unwrap().into_iter().find_map(|reads| reads.secret);
        for (text, name) in [
            ("echo $OPENAI_API_KEY", "OPENAI_API_KEY"),
            ("echo \"key: ${ANTHROPIC_API_KEY}\" | head -c 9", "ANTHROPIC_API_KEY"),
            ("printf '%s' \"$GITHUB_TOKEN\"", "GITHUB_TOKEN"),
            ("printenv PATH AWS_SECRET_ACCESS_KEY", "AWS_SECRET_ACCESS_KEY"),
            ("cat <<< \"$PGPASSWORD\"", "PGPASSWORD"),
            ("[ \"$MYSQL_PWD\" -gt 1 ]", "MYSQL_PWD"),
            ("ls -la; grep -c x a || echo $npm_config__authToken", "npm_config__authToken"),
            ("git log --author=\"$DEPLOY_KEY\"", "DEPLOY_KEY"),
            ("timeout 5 echo $SENTRY_DSN", "SENTRY_DSN"),
            ("[ -n \"$MY_KEY\" = x ]", "MY_KEY"),
        ] {
            assert_eq!(secret(text).as_deref(), Some(name), "{text}");
        }
        for text in [
            "echo $HOME $PWD $OLDPWD ${USER} $PATH",
            "[ -n \"$OPENAI_API_KEY\" ] && echo yes",
            "test -z \"$GITHUB_TOKEN\" || echo no",
            "echo '$OPENAI_API_KEY' $KEYBOARD $GIT_AUTHOR_NAME $SSH_AUTH_SOCK $COMPASS",
            "printenv HOME",
        ] {
            assert_eq!(secret(text), None, "{text}");
        }
    }

    #[test]
    fn looking_at_a_repository_is_harmless() {
        for text in [
            "git status --short --branch",
            "git log --oneline -5",
            "git --no-pager log --oneline -5",
            "git log -SFOO --oneline --graph --all --since=yesterday",
            "git log --format='%h %s' -n 3 -- src",
            "git log -L 1,20:a.rs",
            "git log @{u}..",
            "git diff HEAD~1 -- src",
            "git diff @{upstream}...HEAD --stat",
            "git diff --cached --name-only -U0 -M",
            "git show HEAD:src/a.rs",
            "git show --stat stash@{0}",
            "git for-each-ref --format='%(refname) %(contents:signature)'",
            "git stash show stash@{0} 2>/dev/null; git stash list",
            "git diff --text",
            "git blame -L 1,20 a.rs",
            "git branch",
            "git branch -a -vv",
            "git branch --show-current",
            "git branch --merged main",
            "git branch --contains HEAD",
            "git tag",
            "git tag -l 'v*' --sort=-creatordate",
            "git tag -l v*",
            "git remote -v",
            "git remote get-url origin",
            "git stash list",
            "git stash show -p stash@{0}",
            "git worktree list --porcelain",
            "git submodule status",
            "git reflog -5",
            "git reflog show main",
            "git symbolic-ref --short HEAD",
            "git rev-parse --abbrev-ref HEAD",
            "git rev-parse --show-toplevel",
            "git ls-files --others --exclude-standard",
            "git ls-tree -r --name-only HEAD",
            "git cat-file -p HEAD",
            "git merge-base --is-ancestor a b",
            "git show-ref",
            "git describe --tags --always --dirty",
            "git shortlog -sn",
            "git rev-list --count HEAD",
            "git for-each-ref --sort=-committerdate --format='%(refname)' refs/heads",
            "git grep -n foo -- src",
            "git check-ignore -v a",
            "git config user.name",
            "git config --get remote.origin.url",
            "git config --list --show-origin",
            "git version; git --version",
            "git -C a status",
        ] {
            assert!(all(text).is_some(), "{text}");
        }
    }

    #[test]
    fn what_can_write_or_run_is_not_harmless() {
        for text in [
            "rm x",
            "ls > out",
            "find . -delete",
            "find . -exec rm {} +",
            "find . -fprint x",
            "find . -fls x",
            "find -files0-from x",
            "sort -o out in",
            "sort -uo out in",
            "sort --output=x in",
            "sort --compress-program=sh in",
            "sort --co=sh in",
            "sort -T . in",
            "sort --files0-from=-",
            "wc --files0-from=x",
            "du --files0-from=x",
            "uniq in out",
            "echo x | uniq - OUT",
            "uniq in -c",
            "uniq *",
            "xxd - OUT",
            "xxd -r a",
            "xxd -r - out",
            "rg --pre sh x",
            "rg -z x",
            "rg --hostname-bin x y",
            "fd -x rm",
            "fd foo -X rm",
            "fd -l",
            "tree -o out",
            "tree -R -H .",
            "tree --fromfile x",
            "file -f list",
            "file -p x",
            "file --preserve-date x",
            "file --comp",
            "file -m x a",
            "strings @list",
            "strings *",
            "diff --from-file=x a",
            "jq -f x a",
            "jq -L x . a",
            "jq 'import \"../a\" as $d; $d'",
            "jq 'include \"a\"; .' b",
            "jq 'env.SECRET' a",
            "jq '$ENV' a",
            "jq \"$X\" a",
            "date -s 1",
            "date 01010101",
            "date --se=x",
            "date \"$X\"",
            "date -f x",
            "tree -Po x out .",
            "tree -aIo x out",
            "xxd -groupsize a out",
            "hostname evil",
            "hostname -F x",
            "hostname -f",
            "uptime /var/log/wtmp",
            "fd x --base-directory a",
            "ps auxe",
            "ps aux -e",
            "ps aux -E",
            "ps -axe",
            "ps -auxe",
            "ps -e -x",
            "ps -e x",
            "ps -efo pid",
            "ps -ef -o pid",
            "ps -e -u x",
            "ps -u lee",
            "ps -glee -f",
            "ps -g oenviron",
            "ps -o environ",
            "printenv",
            "printenv $X",
            "printenv *",
            "command ls",
            "sed -i s/a/b/ x",
            "sed s/a/b/ x",
            "sed -n 'w out' x",
            "sed -n '/x/w out' x",
            "sed -n '1p;w out' x",
            "sed -n '1p\nw out' x",
            "sed -n '/[/]/w out\n/p' x",
            "sed -n '/x[/]*y/p' x",
            "sed -n '1e' x",
            "sed -n '1r /etc/passwd' x",
            "sed -n 1p -i x",
            "sed -f x y",
            "sed -n \"$X\" y",
            "awk '{system(\"x\")}'",
            "env ls",
            "env",
            "xargs rm",
            "tee x",
            "less x",
            "yarn --version",
            "cargo test",
            "make version",
            "python version",
            "node version",
            "node -v x",
            "docker version",
            "timeout -k 5 5 rm x",
            "nice -n 5 ls",
        ] {
            assert!(all(text).is_none(), "{text}");
        }
    }

    #[test]
    fn a_repository_is_only_looked_at() {
        for text in [
            "git",
            "git push",
            "git -c core.pager=sh log",
            "git --exec-path=. log",
            "git --git-dir=x log",
            "git -p log",
            "git log --output=x",
            "git diff --output=x",
            "git diff --out=x",
            "git diff --ext-diff",
            "git diff -O order",
            "git log --show-signature",
            "git log --format='%h %G?'",
            "git show --pretty=format:%GK HEAD",
            "git for-each-ref --format='%(signature:grade)'",
            "git log --remerge-diff",
            "git show --textconv HEAD:a",
            "git grep -Osh x",
            "git grep -lOsh x",
            "git grep --open-files=sh x",
            "git cat-file --filters HEAD:a",
            "git cat-file --textconv HEAD:a",
            "git branch new",
            "git branch -l new",
            "git branch -v new",
            "git branch -D old",
            "git branch -m a b",
            "git branch --edit-description",
            "git tag v1",
            "git tag -d v1",
            "git tag -n5 v1",
            "git remote show origin",
            "git remote add a b",
            "git remote -v update",
            "git stash",
            "git stash pop",
            "git stash push -m x",
            "git worktree add ../x",
            "git worktree",
            "git submodule update",
            "git submodule foreach x",
            "git reflog expire --all",
            "git reflog delete a/b",
            "git symbolic-ref HEAD refs/heads/x",
            "git symbolic-ref -d HEAD",
            "git symbolic-ref -m x HEAD",
            "git config user.name x",
            "git config --bool a.b true",
            "git config --all a.b c",
            "git config --unset a.b",
            "git config user.name --get",
            "git config core.fsmonitor '--default=; rm x'",
            "git config -f x a.b -l",
            "git config get a.b --default x",
            "git config --file a --includes --list",
            "git config --edit",
            "git config edit",
            "git config -e",
            "git $X",
            "git log $X",
            "git {push,}",
            "git p?sh",
            "git fetch",
            "git help log",
            "git log --help",
        ] {
            assert!(all(text).is_none(), "{text}");
        }
    }

    #[test]
    fn a_name_alone_says_nothing() {
        for text in
            ["./ls", "/tmp/cat x", "tools/nohup ls", "./timeout 5 ls", ".\\\\ls", "l? x", "$X y"]
        {
            assert!(all(text).is_none(), "{text}");
        }
    }

    #[test]
    fn notices_what_the_shell_makes_of_words() {
        for text in [
            // Braces and variables can bring in options.
            "find . {-delete,}",
            "find . -true$IFS-delete",
            "find . $X",
            "find . -*",
            "grep \"$X\" a",
            "cat {/etc/passwd,x}",
            "cat x{1..3}",
            // So can variables that the line sets, and `$_` is the last word before.
            "X=-delete; find . -name \"$X\"",
            "CI=-v; test \"$CI\" 'a[$(rm x)]'",
            "CI=-vPATH; printf \"$CI\" ./bin; ls",
            "true -delete; find . -name x \"$_\"",
            "CI='../*'; echo $CI",
            "CI=//server/x; test -e \"$CI\"",
            // These change which program `ls` is.
            "PATH=.; ls",
            "PATH=. ls",
            "printf -v PATH .; ls",
            "printf '%n' PATH; ls",
            "printf '%d%%%5n' 1 PATH; ls",
            "printf \"$X\" y",
            // The index of an array can be a command.
            "test -v 'a[$(rm x)]'",
            "[ -v 'a[$(rm x)]' ]",
            "[ $X ]",
            "cd 'x -a -v a[$(rm${IFS}x)]' && [ $PWD ]",
            "[ -n $X ]",
            "[ x -a $PWD ]",
            "[ \"$X\" \"$Y\" ]",
            "[ ! \"$X\" 'a[$(rm x)]' ]",
            "[ -n \"$X\" y ] && [ -n x -a \"$X\" y ]",
            "test -R x",
            "[ a = b",
        ] {
            assert!(all(text).is_none(), "{text}");
        }
        for text in ["sort *", "git log *", "grep x ?", "find . -name *", "[ -f * ]", "ls [a]"] {
            assert!(all(text).unwrap()[0].takes_options, "{text}");
        }
        for text in ["sort ./*", "sort -- *", "echo *", "ls src/*", "grep '*' a"] {
            assert!(!all(text).unwrap()[0].takes_options, "{text}");
        }
        // It has no such end of its options.
        assert!(all("find -- *").is_none());
    }

    #[test]
    fn reports_paths_that_harmless_commands_name() {
        for (text, paths) in [
            ("cat /etc/passwd", &["/etc/passwd"][..]),
            ("cat a.txt - ''", &["a.txt"]),
            ("cat ../x ~/y", &["../x", "~/y"]),
            ("cat \"$HOME/z\"", &["? $HOME/z"]),
            ("find . \"$X\"", &[".", "? $X"]),
            ("git log \"$X\"", &["? $X"]),
            ("cat ~root/x", &["? ~root/x"]),
            ("cat ~+/../x", &["? ~+/../x"]),
            ("cat <\"$X\"", &["? $X"]),
            ("cat <~root/x", &["? ~root/x"]),
            ("echo \"$X\" $Y; [ -n \"$X\" ]", &[]),
            ("[ -e \"$X\" ]", &["? $X"]),
            ("[ a -nt ../b -o -a ../c ]", &["a", "../b", "../c"]),
            ("[ x -a -a ../c ]", &["../c"]),
            ("[ ! -a ../c ]", &["../c"]),
            ("grep -e '$x' a", &["a"]),
            ("grep /api/ src/a", &["src/a"]),
            ("grep -e x /etc/a", &["/etc/a"]),
            ("grep a -e /b", &["/b", "a"]),
            ("grep -C 3 /api/ a", &["a"]),
            ("grep --context 3 a", &["a"]),
            ("grep --file=/etc/a x", &["/etc/a", "x"]),
            ("grep -f../a x", &["../a", "x"]),
            ("grep -nf ../a x", &["../a", "x"]),
            ("grep --files-with-matches /api/ a", &["a"]),
            ("grep ../outside/* .", &[".", "../outside/*"]),
            ("rg --files ../a", &["../a"]),
            ("rg --ignore-file ../b x", &["../b"]),
            ("fd --search-path ../a", &["../a"]),
            ("fd x ../a", &["../a"]),
            ("jq -n --rawfile a ../secret x", &["../secret"]),
            ("jq --slurpfile a ../b . c", &["../b", "c"]),
            ("git blame --contents=../x a", &["../x", "a"]),
            ("git diff --no-index a ../b", &["a", "../b"]),
            ("git config -f ../x a.b", &["../x", "a.b"]),
            ("wc -l </etc/a", &["/etc/a"]),
            ("cut -d/ -f1 a", &["a"]),
            ("cd /etc && ls", &["/etc"]),
            ("diff /dev/null a", &["a"]),
            ("echo /etc", &[]),
            ("echo ../outside/*", &["../outside/*"]),
            ("echo //server/share/*", &["//server/share/*"]),
            ("type //server/x; which //server/y", &["//server/x", "//server/y"]),
            ("find . -newer ../x -samefile ../y", &["../x", "../y", "."]),
            ("date -r ../x; date --reference=../y", &["../x", "../y"]),
            ("realpath --relative-to=/ a", &["/", "a"]),
        ] {
            assert_eq!(reads(text).unwrap(), paths, "{text}");
        }
        let folders = &all("git -C a -C ../b log").unwrap()[0].folders;
        assert_eq!(folders, &["a", "../b"]);
        assert!(all("git -C \"$X\" log").unwrap()[0].unknown.is_some());
    }

    #[test]
    fn some_commands_look_further_than_their_folder() {
        for text in
            ["grep -R x .", "find -L .", "ls -L", "rg -L x", "du -L .", "diff -r a b", "tree -l"]
        {
            assert!(all(text).unwrap()[0].follows_links, "{text}");
        }
        for text in ["grep -r x .", "find .", "ls -lH", "diff --no-dereference a b", "git log"] {
            assert!(!all(text).unwrap()[0].follows_links, "{text}");
        }
        assert_eq!(all("cargo -V").unwrap()[0].versions, ["rust-toolchain", "rust-toolchain.toml"]);
        assert!(all("go version").unwrap()[0].versions.contains(&"go.mod"));
        assert!(all("node -v").unwrap()[0].versions.is_empty());
    }

    #[test]
    fn the_tables_are_well_formed() {
        let mut known = Vec::new();
        for (names, _, options) in PROGRAMS.iter().chain(WITH_WORDS) {
            known.extend(names.split(' '));
            check_table(options);
        }
        for (names, _, tables) in GIT {
            known.extend(names.split(' '));
            tables.iter().for_each(|table| check_table(table));
        }
        assert!(known.iter().all(|name| !name.is_empty()));
    }

    fn check_table(table: &str) {
        for entry in table.split_ascii_whitespace() {
            assert!(entry == "*" || entry.starts_with('-'), "{entry}");
            assert!(!entry.contains(','), "{entry}");
            let name = entry.trim_end_matches(['=', '@', '?', '!']);
            let is_long = name.starts_with("--");
            assert!(!name.contains(['=', '@', '!']), "{entry}");
            assert!(is_long || !name.contains('?'), "{entry}");
        }
    }
}
