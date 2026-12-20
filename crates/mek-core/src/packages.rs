//! mek's list of system packages (#164, docs/settings.md): what a repository may name in its `packages` setting.
//! Every machine has them all, at these versions (`ci/machine/listed-packages.txt`, which a test of `mek-github`
//! compares with [`LIST`]); a job sees only those its repository names, or all of them while it has never set the setting.

/// What a read of the setting says while nobody has set it: every package of the list. It can't be written: a
/// repository that names its packages keeps those when the list grows.
pub const ALL: &str = "all";

/// What the setting says when no package is named.
pub const NONE: &str = "none";

/// One package of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Package {
    /// Ubuntu's name for it.
    pub name: &'static str,
    /// The version the machine's image installs, as apt writes it.
    pub version: &'static str,
}

/// The list, sorted by name. Adding one is a mek release.
pub const LIST: &[Package] = &[
    Package { name: "ffmpeg", version: "7:6.1.1-3ubuntu5" },
    Package { name: "mold", version: "2.30.0+dfsg-1build1" },
    Package { name: "nasm", version: "2.16.01-1build1" },
];

/// The packages `text` names: [`NONE`], or names from [`LIST`] separated by commas, in any order. `None` when a name
/// isn't on the list. The answer is sorted and has each package once.
#[must_use]
pub fn parse(text: &str) -> Option<Vec<&'static Package>> {
    if text.trim() == NONE {
        return Some(Vec::new());
    }
    let names: Vec<&str> = text.split(',').map(str::trim).collect();
    let known = names.iter().all(|name| LIST.iter().any(|p| p.name == *name));
    known.then(|| LIST.iter().filter(|p| names.contains(&p.name)).collect())
}

/// The packages a job sees when its repository's setting is `named`; `None`, never set, is the whole list.
#[must_use]
pub fn seen(named: Option<&[&'static Package]>) -> Vec<&'static Package> {
    named.map_or_else(|| LIST.iter().collect(), <[_]>::to_vec)
}

/// `packages` as the setting stores them: [`parse`] reads it back.
#[must_use]
pub fn text(packages: &[&Package]) -> String {
    if packages.is_empty() { NONE.to_owned() } else { packages.iter().map(|p| p.name).collect::<Vec<_>>().join(",") }
}

/// What the setting accepts, for a refusal.
#[must_use]
pub fn allowed() -> String {
    let names: Vec<&str> = LIST.iter().map(|p| p.name).collect();
    format!("`{NONE}`, or names from mek's list separated by commas: {}", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_on_the_list_are_read_and_each_once_in_order() {
        let read = |t: &str| parse(t).map(|p| text(&p));
        assert_eq!(read("nasm"), Some("nasm".to_owned()));
        assert_eq!(read(" nasm, ffmpeg,nasm "), Some("ffmpeg,nasm".to_owned()));
        assert_eq!(read("none"), Some("none".to_owned()));
        for bad in
            ["", ",", "nasm,", "openssl", "nasm,openssl", "none,nasm", "NASM", "nasm mold", "nasm=2.16", "../nasm", "all", "all,nasm"]
        {
            assert_eq!(read(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_list_is_sorted_and_names_each_package_once() {
        assert!(LIST.windows(2).all(|w| w[0].name < w[1].name));
        assert!(LIST.iter().all(|p| p.name != NONE && p.name != ALL && !p.version.is_empty()));
    }
}
