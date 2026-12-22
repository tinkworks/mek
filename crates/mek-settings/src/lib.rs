//! Settings: one model for every feature that has one (docs/settings.md).
//!
//! Four layers, the later one winning: the server's default (every key has one), the values stored on
//! mek's server for the tenant and for the repository ([`store`]), and the CR's `Mek-*` trailers.
//! [`Settings::get`] returns the value with the layer it came from.
//!
//! Each key has a [`Key::scope`]: the layers allowed to set it. A value from a layer outside the scope
//! is ignored and reported as a [`Warning`]. The CR is the author's text, so a trailer that is
//! unknown, malformed or repeated is skipped with a warning too. A stored value is checked when it is
//! written ([`store::Write`]); one this build doesn't know, left by another version of mek, is skipped
//! with a warning when read. Input over a limit is refused ([`MAX_MESSAGE_BYTES`], [`MAX_TRAILERS`]).
//!
//! [`action`] is the action log every write goes in: who acted, for whom, and how to undo it, with the
//! irreversible exceptions asked twice and a wait an admin can override. [`trust`] is the trust
//! ladder: each person's level in a tenant, every change an entry there.
//!
//! [`vouch`] records vouches and reports per project, for its maintainers to read.
#![deny(clippy::arithmetic_side_effects)]

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub mod action;
pub mod store;
pub mod trust;
pub mod vouch;

/// What a trailer's name starts with.
const TRAILER_PREFIX: &str = "mek-";

/// The longest CR description scanned; for a longer one the CR layer is ignored with a warning.
pub const MAX_MESSAGE_BYTES: usize = 64 * 1024;

/// The most `mek-*` lines in the last paragraph; with more, the CR layer is ignored with a warning.
pub const MAX_TRAILERS: usize = 32;

/// A setting. A new one is a variant here, a line in [`Key::ALL`] and its four methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Key {
    /// Who may run a command on the repository's box with their own sign-in (#284): nobody, people who may
    /// maintain it, or people who may write to it, as GitHub says at the run.
    Boxes,
    /// Whether a result from the owner's own machine counts.
    Trust,
    /// The app's tab list a new member of the tenant starts on: one of `mek_ux::nav::PRESETS`.
    Nav,
    /// The tenant's grotz, the Bazel remote cache of its jobs: the name of its Fly app, which is `grotz-*` and in
    /// mek's own organization (docs/hosting.md). Free text, not a choice; unset is "". Its key is never stored:
    /// mek derives it from the app's name and its own root secret (`mek_machines::grotz`).
    Grotz,
    /// The packages of mek's list the jobs of a repository see (#164, `mek_core::packages`): `none`, or their names
    /// separated by commas; `all`, which can't be written, while nobody has set it. Stored layers only: a change never names one for itself.
    Packages,
    /// How strict the limit is that a vetted person's report puts on the reported person for 24 hours (mek#482,
    /// `vouch::Strictness`): the organization's to say.
    Limit,
    /// Only in tests: a setting any layer may set, to check the layers' order.
    #[cfg(test)]
    Sample,
    /// Only in tests: a setting the CR may not set, to check the scope rules.
    #[cfg(test)]
    Fixed,
    /// Only in tests: a setting only a repository may store, to check a tenant's scope.
    #[cfg(test)]
    Local,
}

impl Key {
    #[cfg(not(test))]
    pub const ALL: &'static [Key] = &[Key::Boxes, Key::Trust, Key::Nav, Key::Grotz, Key::Packages, Key::Limit];
    #[cfg(test)]
    pub const ALL: &'static [Key] =
        &[Key::Boxes, Key::Trust, Key::Nav, Key::Grotz, Key::Packages, Key::Limit, Key::Sample, Key::Fixed, Key::Local];

    /// The name the API, the CLI and the store use. Never `log`: the routes use that word.
    pub fn name(self) -> &'static str {
        match self {
            Key::Boxes => "boxes",
            Key::Trust => "trust",
            Key::Nav => "nav",
            Key::Grotz => "grotz",
            Key::Packages => "packages",
            Key::Limit => "limit",
            #[cfg(test)]
            Key::Sample => "sample",
            #[cfg(test)]
            Key::Fixed => "fixed",
            #[cfg(test)]
            Key::Local => "local",
        }
    }

    /// The key called `name`, if there is one.
    pub fn named(name: &str) -> Option<Key> {
        Key::ALL.iter().copied().find(|k| k.name() == name)
    }

    /// The trailer's name, as written in a commit message.
    pub fn trailer(self) -> &'static str {
        match self {
            Key::Boxes => "Mek-Boxes",
            Key::Trust => "Mek-Trust",
            Key::Nav => "Mek-Nav",
            Key::Grotz => "Mek-Grotz",
            Key::Packages => "Mek-Packages",
            Key::Limit => "Mek-Limit",
            #[cfg(test)]
            Key::Sample => "Mek-Sample",
            #[cfg(test)]
            Key::Fixed => "Mek-Fixed",
            #[cfg(test)]
            Key::Local => "Mek-Local",
        }
    }

    /// The values the setting accepts, the first being the server's default and what a read falls back to (the
    /// most restrictive, except for `limit`).
    pub fn choices(self) -> &'static [&'static str] {
        match self {
            Key::Boxes => &["off", "maintain", "write"],
            Key::Trust => &["remote", "local"],
            // The presets' ids, a new person's first (mek-ux's tests check they agree).
            Key::Nav => &["solo", "team", "admin", "all"],
            // Free text: see `Key::is_text`.
            Key::Grotz | Key::Packages => &[],
            // The default first, not the strictest: a stranger's limits (docs/vouching.md, "The limit").
            Key::Limit => &["stranger", "quiet"],
            #[cfg(test)]
            Key::Sample | Key::Fixed | Key::Local => &["a", "b"],
        }
    }

    /// The layers allowed to set the setting. The server may set every key.
    pub fn scope(self) -> &'static [Source] {
        match self {
            // A CR never lets its own author onto a box: only stored layers say who may.
            Key::Boxes => &[Source::Server, Source::Tenant, Source::Repository],
            // Decided in #98: a CR may set trust either way. A fork's trailers are never read (`Change::fork`).
            Key::Trust => &[Source::Server, Source::Tenant, Source::Repository, Source::Cr],
            // Where a person starts in the app is the tenant's, not a repository's or a change's.
            Key::Nav => &[Source::Server, Source::Tenant],
            // The tenant's alone: a repository's maintainer or a CR's author doesn't choose which app a key goes to.
            Key::Grotz => &[Source::Server, Source::Tenant],
            // The repository's, never a change's: what a job sees is the maintainers' to say.
            Key::Packages => &[Source::Server, Source::Tenant, Source::Repository],
            // The organization's alone, as who may be trusted in it is: not a repository's, never a change's.
            Key::Limit => &[Source::Server, Source::Tenant],
            #[cfg(test)]
            Key::Sample => &[Source::Server, Source::Tenant, Source::Repository, Source::Cr],
            #[cfg(test)]
            Key::Fixed => &[Source::Server, Source::Tenant, Source::Repository],
            #[cfg(test)]
            Key::Local => &[Source::Server, Source::Repository],
        }
    }

    /// Whether the setting is free text, checked by its own rule when written and read, and not one of [`Key::choices`].
    pub fn is_text(self) -> bool {
        matches!(self, Key::Grotz | Key::Packages)
    }

    /// Whether no two tenants may hold the same value: an app's key is derived from its name alone, so a name
    /// two tenants hold would give each of them the other's cache.
    pub fn unique_across_tenants(self) -> bool {
        self == Key::Grotz
    }

    /// The server's default: the first choice, every package (until each repository has named its own), or "" (not set) for other free text.
    fn default_value(self) -> &'static str {
        if self == Key::Packages {
            return mek_core::packages::ALL;
        }
        self.choices().first().copied().unwrap_or("")
    }

    /// Whether `layer` may set the setting.
    pub fn allows(self, layer: Source) -> bool {
        self.scope().contains(&layer)
    }

    fn parse(self, layer: Source, raw: &str) -> Result<Value, Error> {
        let raw = raw.trim();
        if self == Key::Grotz {
            return if mek_core::grotz::valid_app(raw) {
                Ok(Value(raw.to_owned().into()))
            } else {
                Err(Error::BadValue {
                    layer,
                    key: self.name(),
                    value: raw.to_owned(),
                    allowed: format!(
                        "the name of an app: `{}` and then lowercase letters, digits and hyphens, at most {} bytes",
                        mek_core::grotz::PREFIX,
                        mek_core::grotz::MAX_APP
                    ),
                })
            };
        }
        if self == Key::Packages {
            return match mek_core::packages::parse(raw) {
                Some(named) => Ok(Value(mek_core::packages::text(&named).into())),
                None => Err(Error::BadValue { layer, key: self.name(), value: raw.to_owned(), allowed: mek_core::packages::allowed() }),
            };
        }
        match self.choices().iter().find(|c| **c == raw) {
            Some(c) => Ok(Value(Cow::Borrowed(c))),
            None => Err(Error::BadValue { layer, key: self.name(), value: raw.to_owned(), allowed: self.choices().join(", ") }),
        }
    }

    fn not_allowed(self, layer: Source) -> Error {
        Error::NotAllowed { layer, key: self.name(), allowed: self.scope().iter().map(Source::to_string).collect::<Vec<_>>().join(", ") }
    }
}

/// A value one of the key's [`Key::choices`], or, for free text, one its rule took.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Value(Cow<'static, str>);

impl Value {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Where a value came from. Declared lowest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    /// mek's own default.
    Server,
    /// Stored on mek's server for every repository of a tenant (a GitHub owner).
    Tenant,
    /// Stored on mek's server for one repository.
    Repository,
    /// The CR's `Mek-*` trailers.
    Cr,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Source::Server => "server",
            Source::Tenant => "tenant",
            Source::Repository => "repository",
            Source::Cr => "CR",
        })
    }
}

/// A setting's value and the layer that decided it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub value: Value,
    pub source: Source,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{layer}: unknown setting `{key}` (known: {known})")]
    UnknownKey { layer: Source, key: String, known: String },
    #[error("{layer}: `{key}` can't be `{value}` (allowed: {allowed})")]
    BadValue { layer: Source, key: &'static str, value: String, allowed: String },
    #[error("{layer}: `{key}` is set twice")]
    Duplicate { layer: Source, key: &'static str },
    #[error("server: no default for `{0}`")]
    NoDefault(&'static str),
    #[error("{layer}: `{key}` can't be set here (allowed: {allowed})")]
    NotAllowed { layer: Source, key: &'static str, allowed: String },
    #[error("{expected} layer given as {got}")]
    WrongLayer { expected: Source, got: Source },
}

/// Something in a layer that was ignored. The rest of the layer is still read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Warning {
    pub layer: Source,
    pub message: String,
}

impl fmt::Display for Warning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.layer, self.message)
    }
}

/// The settings one layer sets, and what it ignored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layer {
    source: Source,
    values: BTreeMap<Key, Value>,
    warnings: Vec<Warning>,
    /// The names of stored rows [`Layer::from_stored`] skipped.
    dropped: BTreeSet<String>,
}

impl Layer {
    pub fn new(source: Source) -> Layer {
        Layer { source, values: BTreeMap::new(), warnings: Vec::new(), dropped: BTreeSet::new() }
    }

    pub fn source(&self) -> Source {
        self.source
    }

    /// Sets `key` from text as the layer would read it: an error if it isn't one of the choices, is
    /// set twice, or this layer isn't in the key's [`Key::scope`].
    pub fn set(&mut self, key: Key, raw: &str) -> Result<(), Error> {
        let layer = self.source;
        if !key.allows(layer) {
            return Err(key.not_allowed(layer));
        }
        let value = key.parse(layer, raw)?;
        if self.values.contains_key(&key) {
            return Err(Error::Duplicate { layer, key: key.name() });
        }
        self.values.insert(key, value);
        Ok(())
    }

    pub fn get(&self, key: Key) -> Option<Value> {
        self.values.get(&key).cloned()
    }

    /// Every key the layer sets, with its value.
    pub fn values(&self) -> impl Iterator<Item = (Key, &Value)> + '_ {
        self.values.iter().map(|(k, v)| (*k, v))
    }

    /// What was ignored while reading the layer.
    pub fn warnings(&self) -> &[Warning] {
        &self.warnings
    }

    /// Whether a stored row named `name` was skipped when the layer was read ([`Layer::from_stored`]): the layer has
    /// no value for it, but not because none was stored.
    pub fn was_dropped(&self, name: &str) -> bool {
        self.dropped.contains(name)
    }

    fn warn(&mut self, message: String) {
        self.warnings.push(Warning { layer: self.source, message });
    }

    /// Reads the rows stored for a tenant or a repository, `(key, value)`. They were checked when
    /// written, so one that doesn't read now was left by another version of mek (a rollback, or a key
    /// since removed): it is skipped with a warning, never an error, and the rest still counts.
    pub fn from_stored(source: Source, rows: impl IntoIterator<Item = (String, String)>) -> Layer {
        let mut out = Layer::new(source);
        for (name, raw) in rows {
            let result = lookup(source, &name, |k| k.name() == name).and_then(|key| out.set(key, &raw));
            if let Err(e) = result {
                out.warn(format!("stored `{name}` skipped: {e}"));
                out.dropped.insert(name);
            }
        }
        out
    }

    /// Reads the `Mek-*` trailers of a commit message: those in its last paragraph, which is not
    /// its first. Other trailers (`Co-Authored-By`) are not ours and pass. The author is not trusted:
    /// a `mek-*` line that is unknown, malformed, repeated or outside its key's scope is skipped
    /// with a warning, and a message or paragraph over the limits is ignored whole.
    pub fn from_commit_message(message: &str) -> Layer {
        let mut out = Layer::new(Source::Cr);
        if message.len() > MAX_MESSAGE_BYTES {
            out.warn(format!(
                "the description is {} bytes, over the limit of {MAX_MESSAGE_BYTES}; its trailers are ignored",
                message.len()
            ));
            return out;
        }
        let message = message.replace("\r\n", "\n");
        let Some((_, last)) = message.trim_end().rsplit_once("\n\n") else {
            return out;
        };
        let ours = |line: &&str| line.split_once(':').is_some_and(|(n, _)| n.trim().to_ascii_lowercase().starts_with(TRAILER_PREFIX));
        let count = last.lines().filter(ours).count();
        if count > MAX_TRAILERS {
            out.warn(format!("{count} `{TRAILER_PREFIX}*` lines, over the limit of {MAX_TRAILERS}; its trailers are ignored"));
            return out;
        }
        for line in last.lines().filter(ours) {
            let Some((name, raw)) = line.split_once(':') else { continue };
            let name = name.trim();
            let result = lookup(Source::Cr, name, |k| k.trailer().eq_ignore_ascii_case(name)).and_then(|key| out.set(key, raw));
            if let Err(e) = result {
                out.warn(format!("`{name}` skipped: {e}"));
            }
        }
        out
    }
}

fn lookup(layer: Source, name: &str, is: impl Fn(Key) -> bool) -> Result<Key, Error> {
    Key::ALL.iter().copied().find(|k| is(*k)).ok_or_else(|| Error::UnknownKey {
        layer,
        key: name.to_owned(),
        known: Key::ALL.iter().map(|k| if layer == Source::Cr { k.trailer() } else { k.name() }).collect::<Vec<_>>().join(", "),
    })
}

/// The two stored layers for one repository: its tenant's values and its own ([`store::Store::stored`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored {
    pub tenant: Layer,
    pub repository: Layer,
}

impl Default for Stored {
    fn default() -> Self {
        Stored { tenant: Layer::new(Source::Tenant), repository: Layer::new(Source::Repository) }
    }
}

/// What one change brings to a read.
#[derive(Clone, Copy, Debug)]
pub struct Change<'a> {
    /// The CR's commit message.
    pub message: &'a str,
    /// Whether the change comes from a fork. A fork's message is its author's, so its trailers are
    /// ignored: a fork can't set a setting for itself.
    pub fork: bool,
}

/// The four layers for one CR in one repository.
#[derive(Clone, Debug)]
pub struct Settings {
    server: Layer,
    tenant: Layer,
    repository: Layer,
    cr: Layer,
}

impl Settings {
    /// The server's own defaults: every [`Key`] has one, and it is the most restrictive choice.
    pub fn builtin_server() -> Layer {
        let mut l = Layer::new(Source::Server);
        for key in Key::ALL {
            l.values.insert(*key, Value(Cow::Borrowed(key.default_value())));
        }
        l
    }

    /// Reads the CR's message for `change` over the values `stored` for its repository and `server`'s
    /// defaults. What a layer ignored is in [`Settings::warnings`].
    pub fn read(server: Layer, stored: Stored, change: Change<'_>) -> Result<Settings, Error> {
        let mut cr = Layer::from_commit_message(change.message);
        if change.fork {
            if !cr.values.is_empty() {
                cr.warn("the change is from a fork: its trailers are ignored".to_owned());
            }
            cr.values.clear();
        }
        Settings::new(server, stored.tenant, stored.repository, cr)
    }

    /// `server` must set every key: a missing default is an error here, not at a read. Each layer
    /// must be the one it is passed as.
    pub fn new(server: Layer, tenant: Layer, repository: Layer, cr: Layer) -> Result<Settings, Error> {
        let layers = [(Source::Server, &server), (Source::Tenant, &tenant), (Source::Repository, &repository), (Source::Cr, &cr)];
        for (expected, layer) in layers {
            if layer.source != expected {
                return Err(Error::WrongLayer { expected, got: layer.source });
            }
        }
        if let Some(k) = Key::ALL.iter().find(|k| server.get(**k).is_none()) {
            return Err(Error::NoDefault(k.name()));
        }
        Ok(Settings { server, tenant, repository, cr })
    }

    /// Everything the layers ignored, lowest layer first.
    pub fn warnings(&self) -> impl Iterator<Item = &Warning> {
        [&self.server, &self.tenant, &self.repository, &self.cr].into_iter().flat_map(|l| l.warnings.iter())
    }

    /// The CR's value if it set one, else the repository's, else the tenant's, else the server's. A
    /// layer outside the key's scope never counts, whatever it holds.
    pub fn get(&self, key: Key) -> Resolved {
        let layers = [(Source::Cr, &self.cr), (Source::Repository, &self.repository), (Source::Tenant, &self.tenant)];
        for (source, layer) in layers {
            if !key.allows(source) {
                continue;
            }
            if let Some(value) = layer.get(key) {
                return Resolved { value, source };
            }
        }
        // `new` checked it; the fallback is the most restrictive choice.
        let value = self.server.get(key).unwrap_or(Value(Cow::Borrowed(key.default_value())));
        Resolved { value, source: Source::Server }
    }

    /// The Fly app of the tenant's grotz, if the tenant has one: its stored value, checked again here.
    pub fn grotz(&self) -> Option<String> {
        let r = self.get(Key::Grotz);
        (r.source != Source::Server && mek_core::grotz::valid_app(r.value.as_str())).then(|| r.value.as_str().to_owned())
    }

    /// Whether a result from the owner's own machine counts.
    pub fn trust_local(&self) -> (bool, Source) {
        let r = self.get(Key::Trust);
        (r.value.as_str() == "local", r.source)
    }

    /// How strict the limit is that a vetted person's report puts on the reported person (mek#482): the
    /// organization's setting, a stranger's limits unless it says more.
    pub fn limit_strictness(&self) -> vouch::Strictness {
        vouch::Strictness::named(self.get(Key::Limit).value.as_str()).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(source: Source, rows: &[(&str, &str)]) -> Layer {
        Layer::from_stored(source, rows.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())))
    }

    fn tenant(rows: &[(&str, &str)]) -> Layer {
        stored(Source::Tenant, rows)
    }

    fn repo(rows: &[(&str, &str)]) -> Layer {
        stored(Source::Repository, rows)
    }

    fn cr(message: &str) -> Layer {
        Layer::from_commit_message(message)
    }

    fn settings(tenant: Layer, repository: Layer, cr: Layer) -> Settings {
        Settings::new(Settings::builtin_server(), tenant, repository, cr).expect("a value")
    }

    fn empty(source: Source) -> Layer {
        Layer::new(source)
    }

    fn get(s: &Settings, key: Key) -> (&'static str, Source) {
        let r = s.get(key);
        (Box::leak(r.value.as_str().to_owned().into_boxed_str()), r.source)
    }

    fn trust(s: &Settings) -> (&'static str, Source) {
        get(s, Key::Trust)
    }

    const LOCAL: &[(&str, &str)] = &[("trust", "local")];

    fn read(repository: &[(&str, &str)], message: &str, fork: bool) -> Settings {
        let stored = Stored { tenant: empty(Source::Tenant), repository: repo(repository) };
        Settings::read(Settings::builtin_server(), stored, Change { message, fork }).expect("a value")
    }

    #[test]
    fn the_server_decides_when_nothing_overrides_it() {
        let s = settings(empty(Source::Tenant), empty(Source::Repository), empty(Source::Cr));
        assert_eq!(trust(&s), ("remote", Source::Server));
        assert_eq!(s.trust_local(), (false, Source::Server));
    }

    #[test]
    fn the_default_of_every_key_is_its_most_restrictive_choice() {
        for key in Key::ALL {
            let least = if *key == Key::Packages { "all" } else { key.choices().first().copied().unwrap_or("") };
            assert_eq!(Settings::builtin_server().get(*key).expect("a value").as_str(), least);
        }
        assert_eq!(Key::Trust.choices()[0], "remote");
    }

    #[test]
    fn a_tenant_sets_its_grotz_to_an_app_named_grotz_and_nothing_else_counts() {
        let none = settings(empty(Source::Tenant), empty(Source::Repository), empty(Source::Cr));
        assert_eq!(none.grotz(), None);
        assert_eq!(get(&none, Key::Grotz), ("", Source::Server));
        let some = settings(tenant(&[("grotz", "grotz-acme")]), empty(Source::Repository), empty(Source::Cr));
        assert_eq!(some.grotz().as_deref(), Some("grotz-acme"));
        assert_eq!(get(&some, Key::Grotz), ("grotz-acme", Source::Tenant));
        // An app that isn't `grotz-*` is skipped with a warning when read, as it was refused when stored.
        for bad in ["other-app", "grotz", "grotz-a.b", "grotz-A", "grotz-"] {
            let s = settings(tenant(&[("grotz", bad)]), empty(Source::Repository), empty(Source::Cr));
            assert_eq!((s.grotz(), s.warnings().count()), (None, 1), "{bad}");
            assert!(matches!(empty(Source::Tenant).set(Key::Grotz, bad), Err(Error::BadValue { .. })), "{bad}");
        }
        // Neither a repository nor a CR sets it.
        let s = settings(empty(Source::Tenant), repo(&[("grotz", "grotz-acme")]), cr("S\n\nMek-Grotz: grotz-acme\n"));
        assert_eq!(s.grotz(), None);
        assert_eq!(s.warnings().count(), 2);
        assert!(matches!(empty(Source::Repository).set(Key::Grotz, "grotz-acme"), Err(Error::NotAllowed { .. })));
        assert!(matches!(empty(Source::Cr).set(Key::Grotz, "grotz-acme"), Err(Error::NotAllowed { .. })));
    }

    #[test]
    fn packages_are_names_from_meks_list_and_no_change_names_one() {
        let s = settings(tenant(&[("packages", "nasm,ffmpeg")]), empty(Source::Repository), empty(Source::Cr));
        assert_eq!(get(&s, Key::Packages), ("ffmpeg,nasm", Source::Tenant), "stored one way, whatever the order");
        let s = settings(tenant(&[("packages", "nasm")]), repo(&[("packages", "none")]), empty(Source::Cr));
        assert_eq!(get(&s, Key::Packages), ("none", Source::Repository));
        // Never set is a state of its own, shown as `all` and not one to write.
        let s = settings(empty(Source::Tenant), empty(Source::Repository), empty(Source::Cr));
        assert_eq!(get(&s, Key::Packages), ("all", Source::Server));
        assert!(matches!(empty(Source::Repository).set(Key::Packages, "all"), Err(Error::BadValue { .. })));
        let refused = empty(Source::Repository).set(Key::Packages, "nasm,openssl").expect_err("not on the list").to_string();
        assert_eq!(
            refused,
            "repository: `packages` can't be `nasm,openssl` (allowed: `none`, or names from mek's list separated by commas: ffmpeg, mold, nasm)"
        );
        // A fork's trailer, and one of the repository's own change: neither counts.
        for fork in [true, false] {
            let s = read(&[("packages", "mold")], "S\n\nMek-Packages: ffmpeg\n", fork);
            assert_eq!(get(&s, Key::Packages), ("mold", Source::Repository), "fork: {fork}");
            assert_eq!(s.warnings().count(), 1);
        }
    }

    #[test]
    fn each_layer_wins_over_the_ones_below() {
        let s = settings(tenant(LOCAL), empty(Source::Repository), empty(Source::Cr));
        assert_eq!(trust(&s), ("local", Source::Tenant));
        let s = settings(tenant(LOCAL), repo(&[("trust", "remote")]), empty(Source::Cr));
        assert_eq!(trust(&s), ("remote", Source::Repository));
        let s = settings(tenant(&[("sample", "a")]), repo(&[("sample", "a")]), cr("Land it\n\nBody\n\nMek-Sample: b\n"));
        assert_eq!(get(&s, Key::Sample), ("b", Source::Cr));
        let s = settings(tenant(&[("sample", "b")]), empty(Source::Repository), empty(Source::Cr));
        assert_eq!(get(&s, Key::Sample), ("b", Source::Tenant));
        assert_eq!(s.warnings().count(), 0);
    }

    #[test]
    fn an_organization_sets_how_strict_a_limit_is_and_a_repository_or_a_change_cannot() {
        let none = || empty(Source::Cr);
        let s = settings(tenant(&[]), repo(&[]), none());
        assert_eq!(s.limit_strictness(), vouch::Strictness::Stranger, "a stranger's limits by default");
        let s = settings(tenant(&[("limit", "quiet")]), repo(&[]), none());
        assert_eq!((s.limit_strictness(), s.get(Key::Limit).source), (vouch::Strictness::Quiet, Source::Tenant));
        let s = settings(tenant(&[]), repo(&[("limit", "quiet")]), none());
        assert_eq!(s.limit_strictness(), vouch::Strictness::Stranger, "a repository's own value is ignored");
        assert!(empty(Source::Cr).set(Key::Limit, "quiet").is_err());
        assert_eq!(Key::Limit.choices().iter().map(|c| vouch::Strictness::named(c)).collect::<Vec<_>>().len(), 2);
        assert!(Key::Limit.choices().iter().all(|c| vouch::Strictness::named(c).is_some()));
        assert_eq!(vouch::Strictness::ALL.iter().map(|s| s.name()).collect::<Vec<_>>(), Key::Limit.choices());
    }

    #[test]
    fn a_cr_can_set_trust_either_way() {
        // Decided in #98.
        let up = read(&[], "Land it\n\nMek-Trust: local\n", false);
        assert_eq!(trust(&up), ("local", Source::Cr));
        assert_eq!(up.trust_local(), (true, Source::Cr));
        assert_eq!(up.warnings().count(), 0);
        let down = read(LOCAL, "Land it\n\nMek-Trust: remote\n", false);
        assert_eq!(trust(&down), ("remote", Source::Cr));
        assert_eq!(down.trust_local(), (false, Source::Cr));
        assert_eq!(down.warnings().count(), 0);
        assert!(empty(Source::Cr).set(Key::Trust, "local").is_ok());
    }

    #[test]
    fn a_malformed_trust_in_a_cr_is_refused() {
        let layer = cr("Land it\n\nMek-Trust: maybe\n");
        assert_eq!(layer.get(Key::Trust), None);
        assert_eq!(layer.warnings().len(), 1);
        let s = read(LOCAL, "Land it\n\nMek-Trust: maybe\n", false);
        assert_eq!(trust(&s), ("local", Source::Repository));
        assert_eq!(s.warnings().count(), 1);
        assert!(matches!(empty(Source::Cr).set(Key::Trust, "maybe"), Err(Error::BadValue { .. })));
    }

    #[test]
    fn a_cr_cannot_set_what_is_outside_its_scope() {
        let layer = cr("Land it\n\nMek-Fixed: b\n");
        assert_eq!(layer.get(Key::Fixed), None);
        assert_eq!(layer.warnings().len(), 1);
        assert!(layer.warnings()[0].message.contains("can't be set here (allowed: server, tenant, repository)"), "{:?}", layer.warnings());
        let s = settings(empty(Source::Tenant), repo(&[("fixed", "b")]), layer);
        assert_eq!(get(&s, Key::Fixed), ("b", Source::Repository));
        // Even a layer built by hand can't smuggle it in.
        let mut forged = empty(Source::Cr);
        forged.values.insert(Key::Fixed, Value(Cow::Borrowed("b")));
        assert_eq!(get(&settings(empty(Source::Tenant), empty(Source::Repository), forged), Key::Fixed), ("a", Source::Server));
        assert!(matches!(empty(Source::Cr).set(Key::Fixed, "b"), Err(Error::NotAllowed { .. })));
    }

    #[test]
    fn a_tenant_cannot_set_what_only_a_repository_may() {
        let l = tenant(&[("local", "b")]);
        assert_eq!(l.get(Key::Local), None);
        assert_eq!(l.warnings().len(), 1);
        let mut forged = empty(Source::Tenant);
        forged.values.insert(Key::Local, Value(Cow::Borrowed("b")));
        assert_eq!(get(&settings(forged, empty(Source::Repository), empty(Source::Cr)), Key::Local), ("a", Source::Server));
        assert_eq!(
            get(&settings(empty(Source::Tenant), repo(&[("local", "b")]), empty(Source::Cr)), Key::Local),
            ("b", Source::Repository)
        );
    }

    #[test]
    fn a_stored_row_this_build_does_not_read_is_skipped_with_a_warning() {
        // Another version of mek wrote it: an unknown key, a value since removed. The rest still counts.
        let l = repo(&[("trsut", "local"), ("sample", "c"), ("fixed", "b")]);
        assert_eq!(l.get(Key::Fixed).as_ref().map(Value::as_str), Some("b"));
        assert_eq!(l.get(Key::Sample), None);
        let messages: Vec<String> = l.warnings().iter().map(ToString::to_string).collect();
        assert_eq!(
            messages,
            [
                "repository: stored `trsut` skipped: repository: unknown setting `trsut` (known: boxes, trust, nav, grotz, packages, limit, sample, fixed, local)",
                "repository: stored `sample` skipped: repository: `sample` can't be `c` (allowed: a, b)",
            ]
        );
    }

    #[test]
    fn a_layer_given_as_the_wrong_source_is_refused() {
        let wrong =
            Settings::new(Settings::builtin_server(), empty(Source::Tenant), empty(Source::Cr), empty(Source::Cr)).expect_err("an error");
        assert_eq!(wrong, Error::WrongLayer { expected: Source::Repository, got: Source::Cr });
        let wrong = Settings::new(Settings::builtin_server(), empty(Source::Repository), empty(Source::Repository), empty(Source::Cr))
            .expect_err("an error");
        assert_eq!(wrong, Error::WrongLayer { expected: Source::Tenant, got: Source::Repository });
    }

    #[test]
    fn a_fork_gets_no_trailers() {
        let s = read(&[], "S\n\nMek-Trust: local\nMek-Sample: b\n", true);
        assert_eq!(trust(&s), ("remote", Source::Server));
        assert_eq!(get(&s, Key::Sample), ("a", Source::Server));
        assert!(s.warnings().any(|w| w.message.contains("fork")));
        // The same message from the repository itself counts.
        let s = read(&[], "S\n\nMek-Trust: local\nMek-Sample: b\n", false);
        assert_eq!(trust(&s), ("local", Source::Cr));
        assert_eq!(get(&s, Key::Sample), ("b", Source::Cr));
        // A fork that says nothing has nothing to warn about, and the stored values still count for it.
        let s = read(LOCAL, "S\n\nbody\n", true);
        assert_eq!(s.warnings().count(), 0);
        assert_eq!(trust(&s), ("local", Source::Repository));
    }

    #[test]
    fn a_layer_that_is_silent_lets_the_one_below_through() {
        let s = settings(empty(Source::Tenant), empty(Source::Repository), cr("Subject\n\nBody only\n"));
        assert_eq!(trust(&s), ("remote", Source::Server));
        let s = settings(empty(Source::Tenant), repo(LOCAL), cr("Subject\n\nCo-Authored-By: Someone <a@b.c>\n"));
        assert_eq!(trust(&s), ("local", Source::Repository));
        assert_eq!(s.warnings().count(), 0);
    }

    #[test]
    fn a_server_without_a_default_is_refused() {
        let e = Settings::new(empty(Source::Server), empty(Source::Tenant), empty(Source::Repository), empty(Source::Cr))
            .expect_err("an error");
        assert_eq!(e, Error::NoDefault("boxes"));
    }

    #[test]
    fn a_trailer_that_is_unknown_or_malformed_is_skipped_with_a_warning() {
        let l = cr("S\n\nMek-Trsut: local\nMek-Sample: b\n");
        assert_eq!(l.get(Key::Sample).expect("a value").as_str(), "b");
        assert_eq!(l.warnings().len(), 1);
        assert!(l.warnings()[0].message.contains("unknown setting `Mek-Trsut`"), "{:?}", l.warnings());
        assert!(
            l.warnings()[0].message.contains("known: Mek-Boxes, Mek-Trust, Mek-Nav, Mek-Grotz, Mek-Packages, Mek-Limit, Mek-Sample"),
            "{:?}",
            l.warnings()
        );
        let l = cr("S\n\nMek-Sample: sometimes\nMek-Sample:\n");
        assert_eq!(l.get(Key::Sample), None);
        assert_eq!(l.warnings().len(), 2);
        assert_eq!(l.warnings()[0].to_string(), "CR: `Mek-Sample` skipped: CR: `sample` can't be `sometimes` (allowed: a, b)");
        // Set twice: the first stands.
        let l = cr("S\n\nMek-Sample: a\nMek-Sample: b\n");
        assert_eq!(l.get(Key::Sample).expect("a value").as_str(), "a");
        assert!(l.warnings()[0].message.contains("set twice"), "{:?}", l.warnings());
    }

    #[test]
    fn prose_in_the_last_paragraph_does_not_fail_the_read() {
        let s = read(&[], "S\n\nSee below.\nmek-foo: see the docs\nMek-Sample: b\nmek-bar baz: x\n", false);
        assert_eq!(get(&s, Key::Sample), ("b", Source::Cr));
        assert_eq!(s.warnings().count(), 2);
        let l = cr("S\n\nmek-foo: see the docs\n");
        assert_eq!(l.get(Key::Trust), None);
        assert_eq!(l.warnings().len(), 1);
    }

    #[test]
    fn trailers_are_read_the_way_git_reads_them() {
        // Case of the name and of line endings don't matter; spaces around the value neither.
        assert_eq!(cr("S\r\n\r\nmek-sample:   b \r\n").get(Key::Sample).expect("a value").as_str(), "b");
        // Only the last paragraph counts, and not the subject's.
        assert_eq!(cr("S\n\nMek-Sample: b\n\nbody\n").get(Key::Sample), None);
        assert_eq!(cr("Mek-Sample: b\n").get(Key::Sample), None);
        assert_eq!(cr("").get(Key::Sample), None);
    }

    #[test]
    fn input_over_a_limit_is_ignored() {
        // The description: no trailer is read, one warning.
        let long = format!("S\n\n{}\n\nMek-Sample: b\n", "x".repeat(MAX_MESSAGE_BYTES));
        let l = cr(&long);
        assert_eq!(l.get(Key::Sample), None);
        assert_eq!(l.warnings().len(), 1);
        assert!(l.warnings()[0].message.contains("over the limit"), "{:?}", l.warnings());
        // The trailers: the limit itself still reads, one more doesn't.
        let lines = |n: usize| format!("S\n\n{}", "Mek-Sample: b\n".repeat(n));
        let l = cr(&lines(MAX_TRAILERS + 1));
        assert_eq!(l.get(Key::Sample), None);
        assert_eq!(l.warnings().len(), 1);
        assert_eq!(cr(&lines(MAX_TRAILERS)).warnings().len(), MAX_TRAILERS - 1);
    }

    #[test]
    fn every_key_round_trips_through_each_layer_that_may_set_it() {
        for key in Key::ALL {
            assert_eq!(Key::named(key.name()), Some(*key));
            assert_ne!(key.name(), "log", "the routes use `log`");
            for choice in key.choices() {
                let msg = format!("S\n\n{}: {choice}\n", key.trailer());
                for source in [Source::Tenant, Source::Repository] {
                    assert_eq!(key.allows(source), stored(source, &[(key.name(), choice)]).get(*key).is_some());
                }
                assert_eq!(key.allows(Source::Cr), cr(&msg).get(*key).is_some());
            }
            assert!(Settings::builtin_server().get(*key).is_some(), "{key:?} has no default");
        }
    }
}
