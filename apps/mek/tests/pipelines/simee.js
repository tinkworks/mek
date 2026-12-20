// What auto-mobile-oss/simee's Linux jobs in its ci.yml run, as mek calls (#163). The rest of its ci.yml
// (Windows, macOS, /dev/kvm and its own Python checks) stays there, one job at a time (#161).
const p = await plan({
  nothing: ["docs/**", "*.md", "changelog.d/**"],
  check: {
    linux: { paths: ["**"] },
    mac: { paths: ["**/*.rs", "**/Cargo.toml", "Cargo.lock", ".cargo/**", "rust-toolchain.toml"] },
    wasm: { paths: ["crates/sim-core/**", "crates/sim-body/**", "Cargo.lock"] },
  },
  reach: true,
});
// `linux` runs when the change reaches a crate: the crate graph decides, not globs (#159).
const linux = p.linux.run && p.reach.crates.length > 0;
const ci = { profile: "ci" };
const codecs = ["simee/openh264", "simee/hevc", "simee/vp9", "simee/av1"];
const ffmpeg = { SIMEE_REQUIRE_FFMPEG: "1" };
const mac = {
  target: "aarch64-apple-darwin",
  noDefaultFeatures: true,
  cfg: ["simee_no_apple_sdk"],
  env: { LIBSQLITE3_SYS_USE_PKG_CONFIG: "1" },
};

await Promise.all([
  // checks, lock-rules: compile nothing.
  format(),
  format({ files: ["desktop/src/main.rs", "tear/src/main.rs"] }),
  repoRules(),
  lockRules({ second: ["desktop/Cargo.lock", "tear/Cargo.lock", "website/Cargo.lock"] }),
  textLint(),
  shellLint(),
  shellTest({ paths: ["scripts/ci/test-*.sh", "scripts/test-*.sh"] }),

  // linux-lint
  lint({ when: linux, ...ci }),
  // The doc lints of the crates the change reaches, with nothing rendered (docs/rustdoc.md).
  rustdoc({ when: linux, ...ci, packages: p.reach.crates }),
  lint({ when: linux, ...ci, features: [...codecs, "simee-emu/openh264", "simee-emu/hevc", "simee-emu/vp9", "simee-emu/av1"] }),

  // linux, and linux-tls-off: the same crates without the codecs.
  test({ when: linux, ...ci, threads: 8, features: codecs, env: ffmpeg }),
  test({
    when: linux,
    ...ci,
    threads: 8,
    features: codecs,
    env: ffmpeg,
    packages: ["simee-encode", "simee-camera", "simee-netshape", "simee-mcp", "simee-api", "simee"],
  }),
  test({
    when: linux,
    ...ci,
    threads: 8,
    env: ffmpeg,
    packages: ["simee-netshape", "simee-mcp", "simee-api", "simee-api-stream", "simee-camera"],
  }),

  // mac-cross-lint and windows-cross-lint: lint another target from Linux.
  lint({ when: p.mac, ...ci, ...mac }),
  rustdoc({ when: p.mac, ...ci, ...mac, packages: p.reach.crates }),
  lint({ when: p.mac, ...ci, ...mac, workspace: "desktop", noDefaultFeatures: false, env: { ...mac.env, CC_aarch64_apple_darwin: "clang" } }),
  lint({ when: p.mac, ...ci, target: "x86_64-pc-windows-msvc", noDefaultFeatures: true }),

  // wasm
  check({ when: p.wasm, packages: ["simee-core", "simee-body"], target: "wasm32-unknown-unknown" }),
]);
