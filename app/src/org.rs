//! Organization > directory > repository. Directories are optional and nest; they keep
//! repositories organized and carry rules (review policy, limits, required checks) that every
//! repository under them inherits. A value resolves org first, then each directory from the
//! outside in, then the repository: the last one set wins, and says where it came from.

/// Setting name and value.
pub type Rule = (&'static str, &'static str);

pub struct Dir {
    pub name: &'static str,
    pub rules: &'static [Rule],
    pub children: &'static [Node],
}

pub enum Node {
    Dir(Dir),
    Repo(&'static str),
}

pub struct Org {
    pub name: &'static str,
    pub rules: &'static [Rule],
    pub children: &'static [Node],
    /// Repository, setting, value: set on the repository itself.
    pub repo_rules: &'static [(&'static str, &'static str, &'static str)],
    /// The tab list a new member starts on: its `nav` setting, a preset of `mek_ux::nav`.
    pub nav: &'static str,
}

/// Where a value came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum From {
    Org,
    /// The directory's path inside the org, e.g. "payments".
    Dir(String),
    Repo,
}

impl From {
    /// "org", "payments/", "this repository".
    pub fn label(&self) -> String {
        match self {
            From::Org => "org".into(),
            From::Dir(p) => format!("{p}/"),
            From::Repo => "this repository".into(),
        }
    }
}

/// The settings a rule can set, in the order the settings surface lists them.
pub const KEYS: &[&str] = &[
    "review.required",
    "ci.required_checks",
    "billing.limit",
    "review.self_approve_wait",
    "ci.flaky_retry",
    "ci.machine",
    "changes.stale_after",
];

/// A setting's name in words, for where a person reads it rather than sets it.
pub fn plain(key: &str) -> &'static str {
    match key {
        "review.required" => "Approvals a change needs",
        "ci.required_checks" => "Checks a change must pass",
        "billing.limit" => "Spend limit a month",
        "review.self_approve_wait" => "Wait before approving your own",
        "ci.flaky_retry" => "Retry a flaky test",
        "ci.machine" => "Machine for checks",
        "changes.stale_after" => "Stale after",
        _ => "Setting",
    }
}

/// The sample org: `payments/` (ledger, gateway), `web/` (site), and loose repositories.
pub static NORTHWIND: Org = Org {
    name: "northwind",
    rules: &[
        ("review.required", "1 person"),
        ("ci.required_checks", "lint"),
        ("billing.limit", "$25.00"),
        ("review.self_approve_wait", "off"),
        ("ci.flaky_retry", "never"),
        ("ci.machine", "shared-cpu-1x"),
        ("changes.stale_after", "5 days"),
    ],
    children: &[
        Node::Dir(Dir {
            name: "payments",
            rules: &[("review.required", "2 people"), ("ci.required_checks", "lint, test-e2e")],
            children: &[Node::Repo("ledger"), Node::Repo("gateway")],
        }),
        Node::Dir(Dir { name: "web", rules: &[("changes.stale_after", "3 days")], children: &[Node::Repo("site")] }),
        Node::Repo("handbook"),
        Node::Repo("infra"),
    ],
    repo_rules: &[("ledger", "ci.machine", "shared-cpu-2x")],
    nav: "solo",
};

/// An org that never opted into directories: a flat list.
pub static FLAT: Org = Org {
    name: "tinker",
    rules: &[("review.required", "1 person")],
    children: &[Node::Repo("alpha"), Node::Repo("beta"), Node::Repo("gamma")],
    repo_rules: &[],
    nav: "team",
};

impl Org {
    /// The tab list a member who hasn't chosen their own gets: the org's `nav` setting.
    pub fn pins(&self) -> mek_ux::nav::Pins {
        mek_ux::nav::Pins::preset(self.nav).unwrap_or_default()
    }

    pub fn has_dirs(&self) -> bool {
        self.children.iter().any(|n| matches!(n, Node::Dir(_)))
    }

    /// Every repository with the directories above it, outermost first, in tree order.
    pub fn repos(&self) -> Vec<(Vec<&Dir>, &'static str)> {
        fn walk<'a>(nodes: &'a [Node], up: &mut Vec<&'a Dir>, out: &mut Vec<(Vec<&'a Dir>, &'static str)>) {
            for n in nodes {
                match n {
                    Node::Repo(r) => out.push((up.clone(), r)),
                    Node::Dir(d) => {
                        up.push(d);
                        walk(d.children, up, out);
                        up.pop();
                    }
                }
            }
        }
        let mut out = Vec::new();
        walk(self.children, &mut Vec::new(), &mut out);
        out
    }

    /// Every directory's name, outermost first, in tree order.
    pub fn dirs(&self) -> impl Iterator<Item = &'static str> {
        fn walk(nodes: &'static [Node], out: &mut Vec<&'static str>) {
            for n in nodes {
                if let Node::Dir(d) = n {
                    out.push(d.name);
                    walk(d.children, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(self.children, &mut out);
        out.into_iter()
    }

    /// The directory named `name`.
    pub fn dir(&self, name: &str) -> Option<&'static Dir> {
        fn walk(nodes: &'static [Node], name: &str) -> Option<&'static Dir> {
            nodes.iter().find_map(|n| match n {
                Node::Dir(d) if d.name == name => Some(d),
                Node::Dir(d) => walk(d.children, name),
                Node::Repo(_) => None,
            })
        }
        walk(self.children, name)
    }

    /// The repositories under directory `name`, at any depth.
    pub fn repos_in(&self, name: &str) -> Vec<&'static str> {
        self.repos().into_iter().filter(|(ds, _)| ds.iter().any(|d| d.name == name)).map(|(_, r)| r).collect()
    }

    /// The directories from the outermost down to `name` itself, found by walking directories, so
    /// one with no repository under it is found too. Empty if there is none.
    pub fn chain(&self, name: &str) -> Vec<&'static Dir> {
        fn walk(nodes: &'static [Node], name: &str, up: &mut Vec<&'static Dir>) -> bool {
            for n in nodes {
                if let Node::Dir(d) = n {
                    up.push(d);
                    if d.name == name || walk(d.children, name, up) {
                        return true;
                    }
                    up.pop();
                }
            }
            false
        }
        let mut up = Vec::new();
        if walk(self.children, name, &mut up) { up } else { Vec::new() }
    }

    /// The value directory `name` gives `key`, and where it came from: the org's, or the nearest
    /// directory's at or above it.
    pub fn resolve_dir(&self, name: &str, key: &str) -> Option<(&'static str, From)> {
        let find = |rules: &'static [Rule]| rules.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        let mut got = find(self.rules).map(|v| (v, From::Org));
        let chain = self.chain(name);
        let mut path = Vec::new();
        for d in chain {
            path.push(d.name);
            if let Some(v) = find(d.rules) {
                got = Some((v, From::Dir(path.join("/"))));
            }
            if d.name == name {
                break;
            }
        }
        got
    }

    /// The directories above `repo`, outermost first; `None` if the org has no such repository.
    pub fn dirs_of(&self, repo: &str) -> Option<Vec<&Dir>> {
        self.repos().into_iter().find(|(_, r)| *r == repo).map(|(d, _)| d)
    }

    /// "northwind / payments / ledger": for the switcher and breadcrumbs only.
    pub fn path(&self, repo: &str) -> String {
        let mut parts = vec![self.name];
        parts.extend(self.dirs_of(repo).unwrap_or_default().iter().map(|d| d.name));
        parts.push(repo);
        parts.join(" / ")
    }

    /// The value `repo` gets for `key`, and where it came from: org, then each directory from the
    /// outside in, then the repository; the last one set wins.
    pub fn resolve(&self, repo: &str, key: &str) -> Option<(&'static str, From)> {
        let find = |rules: &'static [Rule]| rules.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        let mut got = find(self.rules).map(|v| (v, From::Org));
        let mut path = Vec::new();
        for d in self.dirs_of(repo).unwrap_or_default() {
            path.push(d.name);
            if let Some(v) = find(d.rules) {
                got = Some((v, From::Dir(path.join("/"))));
            }
        }
        if let Some((_, _, v)) = self.repo_rules.iter().find(|(r, k, _)| *r == repo && *k == key) {
            got = Some((v, From::Repo));
        }
        got
    }

    /// Every level that sets `key` for `repo`, outermost first: the org, each directory, the
    /// repository. The last is what `resolve` gives; the one before it is what that replaces.
    pub fn layers(&self, repo: &str, key: &str) -> Vec<(&'static str, From)> {
        let find = |rules: &'static [Rule]| rules.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        let mut got: Vec<(&'static str, From)> = find(self.rules).map(|v| (v, From::Org)).into_iter().collect();
        let mut path = Vec::new();
        for d in self.dirs_of(repo).unwrap_or_default() {
            path.push(d.name);
            if let Some(v) = find(d.rules) {
                got.push((v, From::Dir(path.join("/"))));
            }
        }
        if let Some((_, _, v)) = self.repo_rules.iter().find(|(r, k, _)| *r == repo && *k == key) {
            got.push((v, From::Repo));
        }
        got
    }

    /// The repositories whose name contains `q`, case ignored, in tree order.
    pub fn find(&self, q: &str) -> Vec<&'static str> {
        let q = q.trim().to_lowercase();
        self.repos().into_iter().map(|(_, r)| r).filter(|r| q.is_empty() || r.contains(q.as_str())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layers_name_every_level_that_sets_a_key_and_end_with_the_winner() {
        let l = NORTHWIND.layers("ledger", "review.required");
        assert_eq!(l, vec![("1 person", From::Org), ("2 people", From::Dir("payments".into()))]);
        assert_eq!(l.last().cloned(), NORTHWIND.resolve("ledger", "review.required"));
        let m = NORTHWIND.layers("ledger", "ci.machine");
        assert_eq!(m.iter().map(|x| x.0).collect::<Vec<_>>(), ["shared-cpu-1x", "shared-cpu-2x"]);
        assert_eq!(NORTHWIND.layers("handbook", "billing.limit"), vec![("$25.00", From::Org)]);
    }

    /// An org with a directory inside a directory, and one with no repository under it.
    static NESTED: Org = Org {
        name: "acme",
        rules: &[("review.required", "1 person"), ("billing.limit", "$25.00")],
        children: &[Node::Dir(Dir {
            name: "a",
            rules: &[("review.required", "2 people")],
            children: &[
                Node::Dir(Dir { name: "b", rules: &[("ci.machine", "big")], children: &[Node::Repo("r")] }),
                Node::Dir(Dir { name: "empty", rules: &[], children: &[] }),
            ],
        })],
        repo_rules: &[],
        nav: "solo",
    };

    #[test]
    fn a_nested_directory_resolves_through_its_parents() {
        let o = &NESTED;
        assert_eq!(o.chain("b").iter().map(|d| d.name).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(o.chain("empty").iter().map(|d| d.name).collect::<Vec<_>>(), ["a", "empty"], "found with no repository");
        assert!(o.chain("nope").is_empty());
        assert_eq!(o.resolve_dir("b", "review.required"), Some(("2 people", From::Dir("a".into()))));
        assert_eq!(o.resolve_dir("empty", "review.required"), Some(("2 people", From::Dir("a".into()))), "its parent's, not the org's");
        assert_eq!(o.resolve_dir("b", "ci.machine"), Some(("big", From::Dir("a/b".into()))));
    }

    #[test]
    fn a_value_resolves_org_then_directory_then_repository() {
        let o = &NORTHWIND;
        assert_eq!(o.resolve("handbook", "review.required"), Some(("1 person", From::Org)), "loose: the org's");
        assert_eq!(o.resolve("ledger", "review.required"), Some(("2 people", From::Dir("payments".into()))), "the directory's wins");
        assert_eq!(o.resolve("ledger", "ci.machine"), Some(("shared-cpu-2x", From::Repo)), "the repository's wins");
        assert_eq!(o.resolve("gateway", "ci.machine"), Some(("shared-cpu-1x", From::Org)), "unset below: inherited");
        assert_eq!(o.resolve("site", "changes.stale_after"), Some(("3 days", From::Dir("web".into()))));
        assert_eq!(o.resolve("ledger", "nothing.here"), None);
    }

    #[test]
    fn a_directory_resolves_org_then_itself() {
        assert_eq!(NORTHWIND.resolve_dir("payments", "review.required"), Some(("2 people", From::Dir("payments".into()))));
        assert_eq!(NORTHWIND.resolve_dir("web", "review.required"), Some(("1 person", From::Org)));
        assert_eq!(NORTHWIND.repos_in("payments"), ["ledger", "gateway"]);
        assert_eq!(NORTHWIND.dirs().collect::<Vec<_>>(), ["payments", "web"]);
    }

    #[test]
    fn paths_name_the_directories() {
        assert_eq!(NORTHWIND.path("ledger"), "northwind / payments / ledger");
        assert_eq!(NORTHWIND.path("infra"), "northwind / infra");
        assert_eq!(FLAT.path("beta"), "tinker / beta");
        assert!(NORTHWIND.has_dirs() && !FLAT.has_dirs());
    }

    #[test]
    fn every_repository_is_listed_once_and_found_by_name() {
        let all: Vec<_> = NORTHWIND.repos().into_iter().map(|(_, r)| r).collect();
        assert_eq!(all, ["ledger", "gateway", "site", "handbook", "infra"]);
        assert_eq!(NORTHWIND.find("GATE"), ["gateway"]);
        assert_eq!(NORTHWIND.find("").len(), 5);
    }
}
