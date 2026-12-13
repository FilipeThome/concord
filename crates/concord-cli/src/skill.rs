//! `concord skill install`: copies the agent skill that ships in this binary
//! into the directories coding agents read skills from.

use anyhow::{Context, Result, bail};
use concord_graph::git;
use serde::Serialize;
use std::path::{Path, PathBuf};

/// A file of the skill: path below `concord/` and content.
struct SkillFile {
    path: &'static str,
    text: &'static str,
}

/// A line of every file of the skill. An installed file without it was not
/// written by Concord, whatever its name or front matter.
const MARKER: &str = "<!-- concord skill (managed by `concord skill install`) -->";

// The files live at the workspace root so that the skill can also be copied
// straight from a checkout. `cargo package` of this crate alone would not
// find them; the binary is installed with `cargo install --path` or `--git`.
const FILES: &[SkillFile] = &[
    SkillFile {
        path: "SKILL.md",
        text: include_str!("../../../skills/concord/SKILL.md"),
    },
    SkillFile {
        path: "references/guide.md",
        text: include_str!("../../../skills/concord/references/guide.md"),
    },
];

/// Skill directories used when no `--dir` is given, relative to the
/// repository root or the home directory.
const DEFAULT_DIRS: &[&str] = &[".agents/skills", ".claude/skills"];

const BEGIN: &str = "<!-- concord:begin -->";
const END: &str = "<!-- concord:end -->";

/// What `skill install` did.
#[derive(Debug, Serialize)]
pub struct Installed {
    /// Every file written.
    pub files: Vec<String>,
    /// The `AGENTS.md` whose Concord block was written, with `--agents-md`.
    pub agents_md: Option<String>,
    pub note: &'static str,
}

pub struct Options {
    /// Install under the home directory instead of the repository.
    pub global: bool,
    /// Skill directories to write `concord/` into, instead of the defaults.
    pub dirs: Vec<PathBuf>,
    /// Also write the rules into the repository's `AGENTS.md`.
    pub agents_md: bool,
    /// Replace files that Concord did not write.
    pub force: bool,
}

/// The body of `SKILL.md`, without its front matter and marker line.
fn rules() -> &'static str {
    let text = FILES[0].text;
    let body = text
        .strip_prefix("---")
        .and_then(|rest| rest.split_once("\n---"))
        .map_or(text, |(_, body)| body)
        .trim();
    body.strip_prefix(MARKER).unwrap_or(body).trim()
}

/// Byte offsets of the lines of `text` that consist of `marker` alone. A
/// marker quoted inside a sentence is prose, not a block boundary.
fn marker_lines(text: &str, marker: &str) -> Vec<usize> {
    let mut at = 0;
    let mut found = Vec::new();
    for line in text.split_inclusive('\n') {
        if line.trim() == marker {
            found.push(at + line.find(marker).unwrap_or_default());
        }
        at += line.len();
    }
    found
}

/// `existing` with the Concord block set to `block`: replaced in place when
/// the markers are there, appended otherwise. Text outside the markers and
/// the file's line endings are kept.
fn with_block(existing: &str, block: &str) -> Result<String> {
    // The file's convention is that of its first line.
    let crlf = existing
        .split_once('\n')
        .is_some_and(|(first, _)| first.ends_with('\r'));
    // The embedded text has the line endings of the checkout it was built from.
    let block = format!("{BEGIN}\n{}\n{END}", block.replace("\r\n", "\n"));
    let block = if crlf {
        block.replace('\n', "\r\n")
    } else {
        block
    };
    let eol = if crlf { "\r\n" } else { "\n" };
    let begins = marker_lines(existing, BEGIN);
    let ends = marker_lines(existing, END);
    match (begins.as_slice(), ends.as_slice()) {
        ([], []) => {
            let mut out = existing.to_string();
            if !out.is_empty() {
                if !out.ends_with('\n') {
                    out.push_str(eol);
                }
                out.push_str(eol);
            }
            out.push_str(&block);
            out.push_str(eol);
            Ok(out)
        }
        (&[start], &[end]) if start < end => Ok(format!(
            "{}{block}{}",
            &existing[..start],
            &existing[end + END.len()..]
        )),
        _ => bail!(
            "expected one `{BEGIN}` line followed by one `{END}` line, found {} and {}",
            begins.len(),
            ends.len()
        ),
    }
}

/// Fails when `path` cannot be written as a regular file: it is a
/// directory, or one of its parents exists and is not a directory.
fn check_writable(path: &Path) -> Result<()> {
    if path.is_dir() {
        bail!("{} is a directory", path.display());
    }
    for parent in path.ancestors().skip(1) {
        if parent.is_dir() {
            break;
        }
        if parent.exists() {
            bail!("{} is not a directory", parent.display());
        }
    }
    Ok(())
}

/// Writes the skill. `dir` is where the command runs: any directory of the
/// repository, unused with `global` and when only `dirs` are given.
pub fn install(dir: &Path, options: &Options) -> Result<Installed> {
    let root = || -> Result<PathBuf> {
        if options.global {
            std::env::home_dir().context("cannot find the home directory")
        } else {
            Ok(git::repo_root(dir)?)
        }
    };
    let targets: Vec<PathBuf> = if options.dirs.is_empty() {
        let root = root()?;
        DEFAULT_DIRS.iter().map(|d| root.join(d)).collect()
    } else {
        options.dirs.clone()
    };

    // Check everything before the first write, so that a refusal leaves
    // nothing half installed.
    let mut writes = Vec::new();
    for target in &targets {
        for file in FILES {
            let path = target.join("concord").join(file.path);
            check_writable(&path)?;
            // Only a missing file is free to take. One that cannot be read,
            // or is not text, is somebody's file all the same.
            let ours = match std::fs::read(&path) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).contains(MARKER),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
                Err(e) => return Err(e).with_context(|| path.display().to_string()),
            };
            if !ours && !options.force {
                bail!(
                    "{} exists and is not the Concord skill; use --force to replace it",
                    path.display()
                );
            }
            writes.push((path, file.text.to_string()));
        }
    }
    let mut agents_md = None;
    if options.agents_md {
        let path = root()?.join("AGENTS.md");
        check_writable(&path)?;
        let existing = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        let text = with_block(&existing, rules()).with_context(|| path.display().to_string())?;
        agents_md = Some(path.display().to_string());
        writes.push((path, text));
    }

    let mut files = Vec::new();
    for (path, text) in writes {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| parent.display().to_string())?;
        }
        std::fs::write(&path, text).with_context(|| path.display().to_string())?;
        files.push(path.display().to_string());
    }
    Ok(Installed {
        files,
        agents_md,
        note: "With strict = true in concord.toml, declare these files (`add` when new) before you commit them.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skill_has_front_matter_and_the_rules_do_not() {
        let skill = FILES[0].text;
        let mut lines = skill.lines();
        assert_eq!(lines.next(), Some("---"));
        assert_eq!(lines.next(), Some("name: concord"));
        assert!(lines.next().is_some_and(|l| l.starts_with("description: ")));
        for file in FILES {
            assert!(file.text.contains(MARKER), "{}", file.path);
        }
        assert!(!rules().contains(MARKER));
        assert!(rules().starts_with("# Working with Concord"));
        assert!(!rules().contains("description:"));
    }

    #[test]
    fn the_block_is_appended_then_replaced_in_place() {
        let first = with_block("# Mine\n\nKeep this.", "old").unwrap();
        assert_eq!(
            first,
            format!("# Mine\n\nKeep this.\n\n{BEGIN}\nold\n{END}\n")
        );
        let edited = format!("{first}\n## After\n");
        let second = with_block(&edited, "new").unwrap();
        assert_eq!(
            second,
            format!("# Mine\n\nKeep this.\n\n{BEGIN}\nnew\n{END}\n\n## After\n")
        );
        assert_eq!(with_block(&second, "new").unwrap(), second);
        assert_eq!(with_block("", "x").unwrap(), format!("{BEGIN}\nx\n{END}\n"));
    }

    #[test]
    fn the_block_keeps_crlf_line_endings() {
        let out = with_block("# Mine\r\n", "a\nb").unwrap();
        assert_eq!(out, format!("# Mine\r\n\r\n{BEGIN}\r\na\r\nb\r\n{END}\r\n"));
        assert_eq!(with_block(&out, "a\nb").unwrap(), out);
    }

    #[test]
    fn markers_quoted_in_prose_are_not_a_block() {
        let prose = format!("Rules go between `{BEGIN}` and `{END}`.\nKeep me.\n");
        let out = with_block(&prose, "x").unwrap();
        assert_eq!(out, format!("{prose}\n{BEGIN}\nx\n{END}\n"));
        assert_eq!(with_block(&out, "x").unwrap(), out);
    }

    #[test]
    fn one_stray_crlf_does_not_convert_the_block() {
        let out = with_block("# Mine\nodd\r\n", "a\nb").unwrap();
        assert!(out.ends_with(&format!("{BEGIN}\na\nb\n{END}\n")), "{out:?}");
    }

    #[test]
    fn broken_markers_are_refused() {
        assert!(with_block(&format!("{BEGIN}\nx\n"), "y").is_err());
        assert!(with_block(&format!("{END}\nx\n{BEGIN}\n"), "y").is_err());
        assert!(with_block(&format!("{BEGIN}\n{END}\n{BEGIN}\n{END}\n"), "y").is_err());
    }
}
