//! What `shellLint` may read, for both sides that must agree on it: mek names these files as the job's inputs
//! (`mek-github`), and `mek tool shell-lint` runs its tools in a copy of the tree that has no others.
//!
//! The list is of what is **left out**: every file is an input but one with an ending of [`LEFT_OUT`]. shfmt opens a file
//! with a shell ending, or with none for its shebang; yamllint `*.yml`, `*.yaml` and `.yamllint`; actionlint and zizmor the
//! workflows and their own configuration; and shellcheck, with `external-sources`, whatever a script sources, which only
//! that script says. So what isn't on the list isn't in the copy either: a tool that would open it finds nothing there, and
//! a pass can't have come from it.
//!
//! Where the repository's own configuration sends a tool to other files ([`link_widens`], [`config_widens`]), nothing is
//! left out, on both sides: each decides from the files that are inputs in any case.

/// The endings left out: source code, data, documents and pictures that none of the tools opens by itself, and that
/// nobody sources from a shell script. One per line, sorted. A file with another ending, or none, is an input.
pub const LEFT_OUT: &[&str] = &[
    "bazel", "bzl", "c", "cc", "cpp", "css", "dex", "gif", "go", "h", "html", "java", "jpeg", "jpg", "json", "jsonc", "jsonl", "kt", "kts",
    "lean", "m", "md", "mp4", "otf", "patch", "pdf", "plist", "png", "py", "rs", "sha256", "so", "svg", "swift", "toml", "ts", "tsv",
    "tsx", "ttf", "wasm", "webm", "webp", "woff2", "xml",
];

/// yamllint's configuration, at the root, in the order it looks.
pub const YAMLLINT_CONFIGS: &[&str] = &[".yamllint", ".yamllint.yaml", ".yamllint.yml"];

/// The longest yamllint configuration that is looked through; a longer one counts as widening.
pub const MAX_CONFIG: usize = 64 << 10;

fn name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether the file at `path` is no input. A name that only starts with a dot (`.rs`) has no ending.
#[must_use]
pub fn is_left_out(path: &str) -> bool {
    name(path).rsplit_once('.').is_some_and(|(stem, ending)| !stem.is_empty() && LEFT_OUT.contains(&ending))
}

/// Whether the link at `path` is one that a tool opens by its name, a YAML file or configuration: what it points at may be a
/// file that is left out, so nothing is. shfmt skips every link, and any other is read only where a script sources it.
#[must_use]
pub fn link_widens(path: &str) -> bool {
    let name = name(path);
    let ending = name.rsplit_once('.').map_or("", |(_, ending)| ending);
    name.starts_with('.') || name == "shellcheckrc" || ["yaml", "yml"].iter().any(|yaml| ending.eq_ignore_ascii_case(yaml))
}

/// Whether one of [`YAMLLINT_CONFIGS`], as `text`, may have yamllint read a file that is left out: it sets `yaml-files`, it
/// extends a file of the repository's (which could), or it names a file with an ending of [`LEFT_OUT`]. Read as text, not as YAML:
/// one that writes a key with an escape (a backslash) counts too, and so does what isn't UTF-8 or is over [`MAX_CONFIG`].
#[must_use]
pub fn config_widens(text: &[u8]) -> bool {
    let Some(text) = std::str::from_utf8(text).ok().filter(|text| text.len() <= MAX_CONFIG) else { return true };
    let extends = |line: &str| {
        let own = |rest: &str| {
            let base = rest.split('#').next().unwrap_or_default().trim_matches([' ', '\t', '\r', ':', '"', '\'']);
            !matches!(base, "default" | "relaxed")
        };
        line.split_once("extends").is_some_and(|(before, rest)| !before.contains('#') && own(rest))
    };
    let names_left_out = || {
        text.split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | '*')))
            .any(|word| is_left_out(word.trim_end_matches('.')))
    };
    text.contains('\\') || text.contains("yaml-files") || text.lines().any(extends) || names_left_out()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_list_is_sorted_and_holds_nothing_a_tool_opens_by_itself() {
        assert!(LEFT_OUT.is_sorted_by(|a, b| a < b));
        for ending in ["sh", "bash", "mksh", "bats", "zsh", "dash", "ksh", "yml", "yaml", "env", "txt", "js", "lock", "cfg", "conf", "inc"]
        {
            assert!(!LEFT_OUT.contains(&ending), "{ending}");
        }
    }

    #[test]
    fn only_a_files_last_ending_leaves_it_out() {
        for path in ["src/lib.rs", "a.sh.rs", "x/README.md", ".hidden.json", "BUILD.bazel"] {
            assert!(is_left_out(path), "{path}");
        }
        for path in [
            "run",
            "scripts/a.sh",
            "a.rs.sh",
            "x.rs/run",
            "x.rs/a.yml",
            ".rs",
            "d/.md",
            "a.RS",
            "a.rs~",
            ".editorconfig",
            ".shellcheckrc",
            ".gitignore",
            ".github/actionlint.yaml",
            ".github/actions/x/action.yml",
            ".github/actions/x/index.js",
        ] {
            assert!(!is_left_out(path), "{path}");
        }
    }

    #[test]
    fn a_link_that_a_tool_opens_by_name_widens() {
        for path in [".yamllint", ".github/workflows/ci.yml", "a.yaml", "scripts/.shellcheckrc", "shellcheckrc", "x/.editorconfig"] {
            assert!(link_widens(path), "{path}");
        }
        for path in ["LICENSE", "crates/a/LICENSE", "CLAUDE.md", "scripts/run.sh"] {
            assert!(!link_widens(path), "{path}");
        }
    }

    #[test]
    fn a_yamllint_config_widens_when_it_may_read_other_files() {
        for text in [
            "",
            "extends: default\n",
            "# reads README files; extends nothing\nextends: \"relaxed\" # the shipped one\nignore-from-file: [.gitignore, .yamllint-ignore]\n",
            "extends: default\nignore: |\n  verify/.lake/\n  a/project.yml\nrules:\n  line-length: disable\n",
        ] {
            assert!(!config_widens(text.as_bytes()), "{text}");
        }
        for text in [
            "yaml-files: ['*.yaml', '*.json']\n",
            "\"yaml-files\": ['*']\n",
            "\"yaml\\u002dfiles\": ['*']\n",
            "extends: ci/base.yaml\n",
            "extends:\n  ci/base.yaml\n",
            "{extends: base, rules: {}}\n",
            "ignore-from-file: docs/ignored.md\n",
            "rules:\n  truthy:\n    ignore-from-file: [a.toml]\n",
        ] {
            assert!(config_widens(text.as_bytes()), "{text}");
        }
        assert!(config_widens(&[0xff, 0xfe]) && config_widens(&vec![b' '; MAX_CONFIG + 1]));
    }
}
