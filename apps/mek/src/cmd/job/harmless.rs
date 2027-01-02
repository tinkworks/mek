//! Which cargo configuration a repository may have for a set of compiled dependencies to be kept of it (docs/machines.md,
//! "Compiled dependencies"). A few keys can change what is compiled, or read a file of the repository while it is, and neither
//! the set's manifest nor cargo sees it: vendored sources (`[source]`, `paths`), other files (`include`), an `[env]` with a
//! path. So the keys known to be harmless are named here, and any other means no set.

/// Why `config`, a `.cargo/config.toml`, allows no set.
pub(super) fn check(config: &str) -> Result<(), String> {
    let config: toml::Table = config.parse().map_err(|_| "it isn't TOML that mek reads".to_owned())?;
    for (key, value) in &config {
        let harmless = match key.as_str() {
            // What cargo says and how it downloads, and profiles, which it compares whole for each crate.
            "http" | "net" | "profile" | "term" => true,
            // Cargo lets one take the place of a command that isn't its own, and mek's jobs use these.
            "alias" => each(value, |name, _| !["llvm-cov", "nextest"].contains(&name)),
            "build" => each(value, |key, value| match key {
                "incremental" | "jobs" => true,
                "rustflags" => flags(value),
                // A triple, and no file that describes one.
                "target" => flags(value) && !format!("{value:?}").contains(".json"),
                _ => false,
            }),
            "target" => each(value, |_, target| {
                each(target, |key, value| match key {
                    "linker" => value.as_str().is_some_and(plain),
                    // It runs what was compiled.
                    "runner" => true,
                    "rustflags" => flags(value),
                    // A build script's answer, given in its place.
                    _ => false,
                })
            }),
            "env" => each(value, |_, value| match value {
                toml::Value::String(value) => plain(value),
                value => each(value, |key, value| match key {
                    "value" => value.as_str().is_some_and(plain),
                    "force" => true,
                    "relative" => value.as_bool() == Some(false),
                    _ => false,
                }),
            }),
            _ => false,
        };
        if !harmless {
            return Err(format!("`{key}` in it can change what is compiled unseen"));
        }
    }
    Ok(())
}

fn each(value: &toml::Value, harmless: impl Fn(&str, &toml::Value) -> bool) -> bool {
    value.as_table().is_some_and(|table| table.iter().all(|(key, value)| harmless(key, value)))
}

/// Whether compiler flags, a text or a list of them, name no file and not this machine's own processor. Cargo compares the
/// flags, not what is in a file.
fn flags(value: &toml::Value) -> bool {
    match value {
        toml::Value::String(flags) => plain(flags),
        toml::Value::Array(flags) => flags.iter().all(|flag| flag.as_str().is_some_and(plain)),
        _ => false,
    }
}

/// Whether `text` is no path and no file's (`@file` for the compiler), and asks for no `native` code.
pub(super) fn plain(text: &str) -> bool {
    !text.contains(['/', '\\', '@']) && !text.contains("native")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_configuration_of_known_keys_allows_a_set() {
        for config in [
            "",
            "[alias]\nc = \"check\"\n[env]\nRUST_BACKTRACE = { value = \"short\", force = false }\nA = \"true\"\n",
            "[target.x86_64-pc-windows-msvc]\nlinker = \"rust-lld\"\n[net]\nretry = 3\n[profile.dev]\ndebug = 0\n",
            "[build]\njobs = 2\nrustflags = [\"-Clink-arg=-fuse-ld=mold\"]\n[target.'cfg(unix)']\nrunner = \"scripts/run\"\n",
        ] {
            assert_eq!(check(config), Ok(()), "{config}");
        }
    }

    #[test]
    fn any_other_key_or_a_path_means_no_set() {
        for config in [
            "[source.crates-io]\nreplace-with = \"vendored\"\n[source.vendored]\ndirectory = \"vendor\"\n",
            "[source.mine]\nlocal-registry = \"registry\"\n",
            "paths = [\"../other\"]\n",
            "include = \"other.toml\"\n",
            "[env]\nSCHEMA = { value = \"schema.json\", relative = true }\n",
            "[env]\nSCHEMA = \"/work/src/schema.json\"\n",
            "[build]\nrustflags = [\"-Ctarget-cpu=native\"]\n",
            "[build]\nrustflags = \"-Clink-arg=-Tscripts/link.ld\"\n",
            "[build]\nrustflags = [\"@flags\"]\n",
            "[build]\nrustc-wrapper = \"wrapper\"\n",
            "[build]\ntarget = \"targets/mine.json\"\n",
            "[build]\ntarget = [\"mine.json\"]\n",
            "[target.x86_64-unknown-linux-gnu]\nlinker = \"scripts/cc.sh\"\n",
            "[target.x86_64-unknown-linux-gnu.foo]\nrustc-link-lib = [\"foo\"]\n",
            "[unstable]\nx = true\n",
            "[something]\n",
            "[alias]\nllvm-cov = \"run --config other.toml\"\n",
            "not toml",
        ] {
            assert!(check(config).is_err(), "{config}");
        }
    }
}
