//! Keeps the agent-facing summaries (`llms.txt`, `skills/`) and the entry
//! guides (README, first-run, try-stable) in step with the
//! CLI and the docs of the same commit: every `mistl ...` command they name must
//! parse as a subcommand path with known flags, every link into this
//! repository must resolve, and the guides must offer one published prerelease.
//! Run with `cargo test agent_docs`.

use clap::CommandFactory;
use std::path::{Path, PathBuf};

const REPO_URL: &str = "https://github.com/tik-choco/mistl/";

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// `llms.txt`, `skills/README.md` and every `skills/*/SKILL.md`.
fn agent_files() -> Vec<PathBuf> {
    let root = root();
    let mut files = vec![root.join("llms.txt"), root.join("skills/README.md")];
    let mut skills: Vec<PathBuf> = std::fs::read_dir(root.join("skills"))
        .expect("skills/ exists")
        .filter_map(|e| e.ok())
        .map(|e| e.path().join("SKILL.md"))
        .filter(|p| p.is_file())
        .collect();
    skills.sort();
    assert!(!skills.is_empty(), "skills/ has no SKILL.md");
    files.extend(skills);
    files
}

/// Text that is code: inline backtick spans and lines of fenced blocks.
fn code_snippets(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            out.push(line.split(" #").next().unwrap_or("").to_string());
            continue;
        }
        let mut parts = line.split('`');
        parts.next();
        while let Some(code) = parts.next() {
            out.push(code.to_string());
            parts.next();
        }
    }
    out
}

/// Each `mistl ...` invocation inside a snippet, as tokens after `mistl`.
fn invocations(snippet: &str) -> Vec<Vec<String>> {
    let tokens: Vec<&str> = snippet.split_whitespace().collect();
    let mut out = Vec::new();
    for (i, t) in tokens.iter().enumerate() {
        if matches!(*t, "mistl" | "./mistl") {
            let rest = tokens[i + 1..]
                .iter()
                .take_while(|t| !matches!(**t, "|" | "&&" | ";" | "--"))
                .map(|t| t.to_string())
                .collect();
            out.push(rest);
        }
    }
    out
}

/// The pages a first-time user reads, in every language.
fn entry_guides() -> Vec<PathBuf> {
    ["README", "docs/first-run", "docs/try-stable"]
        .iter()
        .flat_map(|page| ["", ".ja", ".zh"].map(|lang| root().join(format!("{page}{lang}.md"))))
        .collect()
}

fn has_flag(cmd: &clap::Command, flag: &str) -> bool {
    let name = flag.trim_start_matches('-');
    let name = name.split('=').next().unwrap_or(name);
    cmd.get_arguments().any(|a| {
        if flag.starts_with("--") {
            a.get_long() == Some(name) || a.get_all_aliases().is_some_and(|al| al.contains(&name))
        } else {
            name.chars().count() == 1 && a.get_short() == name.chars().next()
        }
    })
}

/// Checks one invocation against the CLI; returns a reason on failure.
fn check_invocation(root: &clap::Command, args: &[String]) -> Result<(), String> {
    let mut cmd = root;
    let mut descending = true;
    for arg in args {
        if arg.starts_with('$') || arg == "..." {
            descending = false;
            continue;
        }
        if arg.starts_with('-') {
            if !has_flag(cmd, arg) {
                return Err(format!("`mistl {}` has no flag {arg}", cmd.get_name()));
            }
            continue;
        }
        if !descending {
            continue;
        }
        if let Some(sub) = cmd.find_subcommand(arg) {
            cmd = sub;
            continue;
        }
        descending = false;
        // A placeholder (`CID`, `<command>`) or a value is fine where the
        // command takes positionals; a lowercase word where only
        // subcommands fit is a misspelt or removed command.
        let placeholder = arg.starts_with('<') || arg.chars().any(|c| c.is_ascii_uppercase());
        let takes_values = cmd.get_positionals().next().is_some();
        if cmd.has_subcommands() && !takes_values && !placeholder {
            return Err(format!("`{}` has no subcommand `{arg}`", cmd.get_name()));
        }
    }
    Ok(())
}

#[test]
fn agent_docs_name_existing_commands() {
    let mut cli = crate::cli::Cli::command();
    cli.build();
    let mut errors = Vec::new();
    let mut checked = 0;
    for file in agent_files().into_iter().chain(entry_guides()) {
        let text = std::fs::read_to_string(&file).unwrap();
        for snippet in code_snippets(&text) {
            for args in invocations(&snippet) {
                checked += 1;
                if let Err(e) = check_invocation(&cli, &args) {
                    errors.push(format!("{}: `{}`: {e}", file.display(), snippet.trim()));
                }
            }
        }
    }
    assert!(checked > 10, "found only {checked} mistl commands");
    assert!(errors.is_empty(), "stale commands:\n{}", errors.join("\n"));
}

/// Markdown link targets: `](target)`.
fn link_targets(text: &str) -> Vec<String> {
    text.split("](")
        .skip(1)
        .filter_map(|s| s.split(')').next())
        .map(|s| s.split_whitespace().next().unwrap_or("").to_string())
        .collect()
}

/// The repository path a link points to, if it points into this repository.
fn repo_path(file: &Path, target: &str) -> Option<PathBuf> {
    let target = target.split('#').next().unwrap_or("");
    if target.is_empty() {
        return None;
    }
    if let Some(rest) = target.strip_prefix(REPO_URL) {
        // blob/<ref>/<path> or tree/<ref>/<path>; `main` is the stable docs.
        let mut parts = rest.splitn(3, '/');
        let kind = parts.next()?;
        let reference = parts.next()?;
        if !matches!(kind, "blob" | "tree") || reference != "main" {
            return None;
        }
        return Some(root().join(parts.next().unwrap_or("")));
    }
    if target.contains("://") || target.starts_with("mailto:") {
        return None;
    }
    Some(file.parent().unwrap().join(target))
}

#[test]
fn agent_docs_links_resolve() {
    let mut errors = Vec::new();
    for file in agent_files().into_iter().chain(entry_guides()) {
        let text = std::fs::read_to_string(&file).unwrap();
        for target in link_targets(&text) {
            if let Some(path) = repo_path(&file, &target)
                && !path.exists()
            {
                errors.push(format!("{}: {target}", file.display()));
            }
        }
    }
    assert!(errors.is_empty(), "broken links:\n{}", errors.join("\n"));
}

#[test]
fn agent_skills_have_front_matter() {
    for file in agent_files()
        .into_iter()
        .filter(|f| f.ends_with("SKILL.md"))
    {
        let text = std::fs::read_to_string(&file)
            .unwrap()
            .replace("\r\n", "\n");
        let dir = file
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        let front = text
            .strip_prefix("---\n")
            .and_then(|t| t.split("\n---\n").next())
            .unwrap_or_else(|| panic!("{}: no front matter", file.display()));
        let field = |key: &str| {
            front
                .lines()
                .find_map(|l| l.strip_prefix(key).map(|v| v.trim().to_string()))
                .unwrap_or_default()
        };
        assert_eq!(
            field("name:"),
            dir,
            "{}: name must match the directory",
            file.display()
        );
        let description = field("description:");
        assert!(
            !description.is_empty() && description.len() <= 1024,
            "{}: description must be 1..=1024 characters",
            file.display()
        );
    }
}

#[test]
fn invocation_check_rejects_stale_commands() {
    let mut cli = crate::cli::Cli::command();
    cli.build();
    let ok = |s: &str| check_invocation(&cli, &invocations(s)[0]).is_ok();
    assert!(ok("mistl board mcp --as NAME"));
    assert!(ok("mistl store get CID --output FILE"));
    assert!(ok("mistl <command> --help"));
    assert!(!ok("mistl board mcpp"));
    assert!(!ok("mistl status --no-such-flag"));
}

/// The guides to features that the stable release does not have.
const PRERELEASE_GUIDES: [&str; 9] = [
    "docs/agentnet.md",
    "docs/agentnet-demo.md",
    "docs/agentnet-demo.ja.md",
    "docs/board.md",
    "docs/companion.md",
    "docs/configuration.md",
    "docs/lm.md",
    "docs/tunnel-invite.md",
    "docs/vm.md",
];

/// The newest prerelease a page links to, as (`v0.4.0-beta.4`, 4).
fn newest_prerelease(text: &str) -> Option<(String, u32)> {
    let prefix = format!("{REPO_URL}releases/tag/");
    link_targets(text)
        .iter()
        .filter_map(|t| t.strip_prefix(&prefix))
        .filter_map(|tag| Some((tag.to_string(), tag.split_once("-beta.")?.1.parse().ok()?)))
        .max_by_key(|(_, n)| *n)
}

/// Released features must point to one published prerelease, not to a build of
/// `develop`. This does not check that the prerelease really has the feature.
#[test]
fn guides_offer_the_same_prerelease_instead_of_a_develop_build() {
    let read = |p: &Path| std::fs::read_to_string(p).unwrap();
    let expected = newest_prerelease(&read(&root().join("README.md")))
        .expect("README.md links a prerelease")
        .0;
    let mut files = entry_guides();
    files.extend(
        agent_files()
            .into_iter()
            .filter(|f| !f.ends_with("skills/README.md")),
    );
    files.extend(PRERELEASE_GUIDES.iter().map(|p| root().join(p)));
    let mut errors = Vec::new();
    for file in files {
        let text = read(&file);
        let found = newest_prerelease(&text).map(|(tag, _)| tag);
        if found.as_ref() != Some(&expected) {
            errors.push(format!(
                "{}: offers {found:?}, README.md offers {expected}",
                file.display()
            ));
        }
        for stale in [
            "Development version only",
            "no release has yet",
            "(dev)",
            "（開発版）",
            "（开发版）",
            "`develop` branch",
            "`develop` ブランチ",
            "`develop` 分支",
        ] {
            if text.contains(stale) {
                errors.push(format!("{}: still says {stale:?}", file.display()));
            }
        }
    }
    assert!(errors.is_empty(), "version notes:\n{}", errors.join("\n"));
}
