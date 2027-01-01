"""One macro per workspace crate: the library and its unit tests, from the crate's Cargo.toml."""

load("@crates//:defs.bzl", "aliases", "all_crate_deps")
load("@rules_rust//cargo:defs.bzl", "extract_cargo_lints")
load("@rules_rust//rust:defs.bzl", "rust_library", "rust_test")

# Never an input, whatever directory a command wrote them to.
SECRETS = ["**/.env*", "**/*.env", "**/certs/**", "**/*.key", "**/*.pem", "**/.tear-failures/**"]

def crate_files():
    """`:lints` from Cargo.toml, and `:repo_files`, the crate's files for tests that read the checkout."""
    extract_cargo_lints(
        name = "lints",
        manifest = "Cargo.toml",
        workspace = "//:Cargo.toml",
    )
    native.filegroup(
        name = "repo_files",
        # Named, like the root's: a remote test uploads them, and `mek env` writes secrets to `.env`.
        srcs = native.glob(
            [
                "BUILD.bazel",
                "Cargo.toml",
                "LICENSE-*",
                "README.md",
                "build.rs",
                "migrations/**",
                "src/**",
                "tests/**",
            ],
            allow_empty = True,
            exclude = SECRETS,
        ),
        visibility = ["//visibility:public"],
    )

def mek_library(name, deps = [], dev_deps = [], compile_data = [], data = [], crate_features = [], rustc_env = {}, test_env = {}, test_timeout = None):
    """A library crate. `deps` and `dev_deps` are the workspace's own crates; the rest is in Cargo.toml.

    `test_timeout` is for unit tests that need more than a small test's 60 s."""
    crate_files()
    rust_library(
        name = name,
        srcs = native.glob(["src/**/*.rs"]),
        aliases = aliases(),
        compile_data = compile_data,
        crate_features = crate_features,
        lint_config = ":lints",
        crate_name = name.replace("-", "_"),
        proc_macro_deps = all_crate_deps(proc_macro = True),
        rustc_env = rustc_env,
        visibility = ["//visibility:public"],
        deps = all_crate_deps(normal = True) + deps,
    )
    rust_test(
        name = "unit",
        size = "small",
        timeout = test_timeout,
        aliases = aliases(normal_dev = True, proc_macro_dev = True),
        crate = ":" + name,
        data = [":repo_files", "//:Cargo.toml"] + data,
        env = {"CARGO_MANIFEST_DIR": native.package_name()} | test_env,
        lint_config = ":lints",
        proc_macro_deps = all_crate_deps(proc_macro_dev = True),
        deps = all_crate_deps(normal_dev = True) + dev_deps,
    )
