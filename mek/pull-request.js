// What a pull request to tinkworks/mek has to pass, as mek itself runs it (docs/design.md).
// It calls the functions that need no machine: `plan`, `lockRules`, `repoRules` and `nagz`, which lints as clippy does
// for the lints it has; clippy itself is in ci.yml.
// The rest of what `.github/workflows/ci.yml` checks (format, lint, test and the rest, which need a
// machine) still comes from there, not from this file, until those functions exist (#50).
//
// `plan`'s config is `ci-verdict.toml`'s `nothing` and `[check.rust]`, copied by hand; a test in
// crates/mek-github runs both over the same paths and fails when they drift.
const { rust } = await plan({
  // No `full` paths, as ci-verdict.toml has none. A path that nothing below covers runs every check.
  full: [],
  nothing: [
    "*.md",
    ".bazel*",
    ".bazel*/**",
    ".claude/**",
    ".editorconfig",
    ".github/**/*.md",
    ".github/CODEOWNERS",
    ".github/ISSUE_TEMPLATE/**",
    ".github/dependabot.yml",
    ".github/labels.tsv",
    ".shellcheckrc",
    "LICENSE*",
    "_typos.toml",
    "bazel/**",
    "docs/**",
    "scripts/repo/**",
    "scripts/template/**",
  ],
  check: {
    rust: {
      paths: [
        "**/Cargo.toml",
        ".cargo/**",
        ".config/**",
        ".devcontainer/**",
        ".dockerignore",
        ".gitattributes",
        ".githooks/**",
        ".github/workflows/*.yml",
        ".gitignore",
        ".template.toml",
        "AGENTS.md",
        "BUILD.bazel",
        "CONTRIBUTING.md",
        "Cargo.lock",
        "MODULE.bazel",
        "Makefile",
        "README.md",
        "apps/**",
        "bacon.toml",
        "ci/**",
        "clippy.toml",
        "crates/**",
        "deny.toml",
        "docker-compose.yml",
        "docs/design.md",
        "docs/hosting.md",
        "fly.toml",
        "mek/**",
        "repo-rules.toml",
        "rust-toolchain.toml",
        "rustfmt.toml",
        "scripts/*",
        "scripts/ci/**",
      ],
    },
  },
});

await Promise.all([
  // Compiles nothing.
  repoRules(),
  lockRules({ when: rust }),
  nagz({ when: rust }),
]);
