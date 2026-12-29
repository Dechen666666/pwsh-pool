//! Read-only Git shortcuts. Ambiguous shell syntax stays on the usual route.
use std::process::Command;

const GIT: &str = r"C:\Program Files\Git\mingw64\bin\git.exe";

fn path(word: &str) -> bool {
    !word.starts_with(['-', '/'])
        && !word.split('/').any(|part| part == "..")
        && word
            .chars()
            .all(|c| c.is_alphanumeric() || "_-./+".contains(c))
}

fn count(value: &str) -> bool {
    !value.is_empty() && value.len() <= 5 && value.bytes().all(|b| b.is_ascii_digit())
}

fn allowed(name: &str, args: &[&str]) -> bool {
    let cut = args.iter().position(|&s| s == "--").unwrap_or(args.len());
    if cut < args.len()
        && (!matches!(name, "status" | "diff" | "log" | "ls-files")
            || !args[cut + 1..].iter().all(|p| path(p)))
    {
        return false;
    }
    let opts = &args[..cut];
    match name {
        "status" => opts.iter().all(|&s| {
            matches!(
                s,
                "-s" | "-b"
                    | "-sb"
                    | "-bs"
                    | "-uno"
                    | "-uall"
                    | "-unormal"
                    | "--short"
                    | "--branch"
                    | "--porcelain"
                    | "--porcelain=v1"
                    | "--porcelain=v2"
                    | "--untracked-files=no"
                    | "--untracked-files=normal"
                    | "--untracked-files=all"
            )
        }),
        "diff" => opts.iter().all(|&s| {
            matches!(
                s,
                "--stat"
                    | "--numstat"
                    | "--shortstat"
                    | "--name-only"
                    | "--name-status"
                    | "--cached"
                    | "--staged"
                    | "--check"
                    | "--summary"
                    | "--quiet"
                    | "--exit-code"
                    | "--no-color"
                    | "--no-ext-diff"
                    | "--no-textconv"
                    | "HEAD"
            )
        }),
        "ls-files" => opts.iter().all(|&s| {
            matches!(
                s,
                "--cached"
                    | "--deleted"
                    | "--modified"
                    | "--others"
                    | "--exclude-standard"
                    | "--stage"
                    | "--unmerged"
                    | "--full-name"
                    | "--eol"
                    | "-s"
                    | "-m"
                    | "-o"
            ) || path(s)
        }),
        "log" => {
            let mut words = opts.iter().copied();
            while let Some(s) = words.next() {
                if s == "-n" {
                    if !words.next().is_some_and(count) {
                        return false;
                    }
                    continue;
                }
                let known = matches!(
                    s,
                    "--oneline"
                        | "--decorate"
                        | "--no-decorate"
                        | "--stat"
                        | "--name-only"
                        | "--name-status"
                        | "--no-color"
                        | "--no-merges"
                        | "HEAD"
                ) || s.strip_prefix('-').is_some_and(count)
                    || s.strip_prefix("--max-count=").is_some_and(count)
                    || s.strip_prefix("-n").is_some_and(count);
                if !known {
                    return false;
                }
            }
            true
        }
        "rev-parse" => matches!(
            opts,
            ["--show-toplevel"]
                | ["--git-dir"]
                | ["--is-inside-work-tree"]
                | ["HEAD"]
                | ["--short" | "--verify" | "--abbrev-ref", "HEAD"]
        ),
        "branch" => opts == ["--show-current"],
        "worktree" => matches!(opts, ["list"] | ["list", "--porcelain"]),
        "--version" => opts.is_empty(),
        _ => false,
    }
}

pub fn command(cwd: &str, cmd: &str) -> Option<Command> {
    if !cmd.trim_start_matches([' ', '\t']).starts_with("git") {
        return None;
    }
    let mut words = cmd.split([' ', '\t']).filter(|s| !s.is_empty());
    if words.next()? != "git" {
        return None;
    }
    let name = words.next()?;
    let args: Vec<_> = words.collect();
    if !allowed(name, &args) {
        return None;
    }
    let mut git = Command::new(GIT);
    git.current_dir(cwd)
        .env_remove("GIT_EXTERNAL_DIFF")
        .env_remove("GIT_DIFF_OPTS")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_PARAMETERS")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("LC_ALL", "C.UTF-8")
        .args(["--no-pager", "--no-optional-locks", "--no-lazy-fetch"]);
    for setting in [
        "core.fsmonitor=false",
        "core.untrackedCache=false",
        "core.quotePath=false",
        "core.hooksPath=NUL",
        "color.ui=false",
        "color.status=false",
        "color.branch=false",
        "log.showSignature=false",
    ] {
        git.args(["-c", setting]);
    }
    git.arg(name);
    if matches!(name, "diff" | "log") {
        git.args(["--no-ext-diff", "--no-textconv", "--no-color"]);
    }
    git.args(args);
    Some(git)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_known_read_queries() {
        for cmd in [
            "git status --short --branch",
            "git status --porcelain=v2 -uno",
            "git diff --stat HEAD",
            "git diff --cached -- src/中文.rs",
            "git ls-files -- src",
            "git log -1 --oneline",
            "git log -n 5 --oneline",
            "git rev-parse --show-toplevel",
            "git branch --show-current",
            "git worktree list --porcelain",
        ] {
            assert!(command(".", cmd).is_some(), "{cmd}");
        }
        let git = command(".", "git diff --stat").unwrap();
        for flag in [
            "--no-pager",
            "--no-optional-locks",
            "--no-lazy-fetch",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "core.fsmonitor=false",
        ] {
            assert!(git.get_args().any(|arg| arg == flag), "{flag}");
        }
    }

    #[test]
    fn rejects_mutation_expansion_and_unknown_flags() {
        for cmd in [
            "git add .",
            "git -c core.fsmonitor=x status",
            "git -C other status",
            "git diff --output=file",
            "git diff --ext-diff",
            "git diff --textconv",
            "git diff --no-index a b",
            "git worktree prune",
            "git branch new",
            "git log --show-signature",
            "git log --format=%G?",
            "git rev-parse --parseopt",
            "git status --ignored",
            "git status && git status",
            "git status | head",
            "git status\n",
            "git ls-files -- *.rs",
            "git ls-files -- 'src'",
            "git ls-files -- $PWD",
            "git ls-files -- ../dir",
            "git ls-files -- --output=a",
        ] {
            assert!(command(".", cmd).is_none(), "{cmd}");
        }
    }
}
