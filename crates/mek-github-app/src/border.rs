//! The crate's border (README.md): what it may depend on. waaagh builds it from a pinned commit of mek, so each
//! dependency is one that waaagh builds too, and none is another mek crate or a crate that logs.

/// Every dependency the library has. Another needs a reason in README.md, and a line here.
const DEPENDENCIES: &[&str] = &["base64", "ring", "rustls-pki-types", "serde_json"];

/// Every dependency its tests have: waaagh never builds them.
const DEV_DEPENDENCIES: &[&str] = &["mek-testkit"];

/// Each dependency in `manifest` as (section, name). A line that isn't `<name>.workspace = true` in a section of
/// dependencies is an error: a path, a git source or a renamed package could bring in any crate.
fn dependencies(manifest: &str) -> Result<Vec<(String, String)>, String> {
    let mut section = String::new();
    let mut out = Vec::new();
    for line in manifest.lines().map(str::trim).filter(|line| !line.is_empty() && !line.starts_with('#')) {
        if let Some(header) = line.strip_prefix('[').and_then(|rest| rest.strip_suffix(']')) {
            section = header.trim().to_owned();
            if section.contains("dependencies") && !matches!(section.as_str(), "dependencies" | "dev-dependencies") {
                return Err(format!("[{section}]: only [dependencies] and [dev-dependencies], each `<name>.workspace = true`"));
            }
            continue;
        }
        if section.contains("dependencies") {
            let name = line.strip_suffix(".workspace = true").filter(|name| !name.contains(['=', '{', ' ', '"']));
            let name = name.ok_or_else(|| format!("[{section}] {line}: write `<name>.workspace = true`"))?;
            out.push((section.clone(), name.to_owned()));
        }
    }
    Ok(out)
}

/// The names in `manifest` beyond those allowed above, each with its section.
fn beyond_the_border(manifest: &str) -> Result<Vec<String>, String> {
    let listed = dependencies(manifest)?;
    let allowed = |section: &str, name: &str| match section {
        "dependencies" => DEPENDENCIES.contains(&name),
        _ => DEV_DEPENDENCIES.contains(&name),
    };
    Ok(listed.into_iter().filter(|(section, name)| !allowed(section, name)).map(|(section, name)| format!("[{section}] {name}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = include_str!("../Cargo.toml");
    const BUILD: &str = include_str!("../BUILD.bazel");

    #[test]
    fn the_crate_depends_on_no_mek_crate_and_nothing_that_logs() {
        assert_eq!(beyond_the_border(MANIFEST), Ok(vec![]), "a new dependency: see README.md, \"Border\"");
        let listed = dependencies(MANIFEST).expect("read");
        assert!(!listed.iter().any(|(section, name)| section == "dependencies" && name.starts_with("mek")), "{listed:?}");
    }

    /// Bazel names the workspace's own crates apart from Cargo.toml: the library none, its tests mek-testkit.
    #[test]
    fn bazel_names_the_same_border() {
        let named: Vec<&str> = BUILD.match_indices("//crates/").filter_map(|(at, _)| BUILD[at..].split('"').next()).collect();
        assert_eq!(named, ["//crates/mek-testkit"], "{BUILD}");
        assert!(BUILD.contains("dev_deps = [\"//crates/mek-testkit\"]"), "{BUILD}");
    }

    /// The check fails on each way a crate could come in, so a test notices it.
    #[test]
    fn the_check_notices_what_crosses_the_border() {
        let with = |extra: &str| format!("{MANIFEST}{extra}");
        let beyond = |extra: &str| beyond_the_border(&with(extra));
        assert_eq!(beyond("\n[dependencies]\nmek-core.workspace = true\n"), Ok(vec!["[dependencies] mek-core".to_owned()]));
        assert_eq!(beyond("\n[dependencies]\ntracing.workspace = true\n"), Ok(vec!["[dependencies] tracing".to_owned()]));
        assert_eq!(beyond("\n[dev-dependencies]\nmek-runs.workspace = true\n"), Ok(vec!["[dev-dependencies] mek-runs".to_owned()]));
        for refused in [
            "\n[dependencies]\nmek-core = { path = \"../mek-core\" }\n",
            "\n[dependencies]\nhmac = { workspace = true, package = \"mek-core\" }\n",
            "\n[dependencies.mek-core]\nworkspace = true\n",
            "\n[target.'cfg(unix)'.dependencies]\nmek-core.workspace = true\n",
            "\n[build-dependencies]\nmek-core.workspace = true\n",
        ] {
            assert!(beyond(refused).is_err(), "{refused}");
        }
    }
}
