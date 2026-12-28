//! A `bazel` job that failed on what its slot remembers, not on the code: Bazel's output base outlives a job, and says of
//! an output that only the remote cache holds that it is there. Once that cache has lost it (it was emptied, or evicted
//! it), every build on the slot that needs the file fails, until the output base is dropped (`super::room`).

#![deny(clippy::arithmetic_side_effects)]

/// Bazel's exit code when the remote cache lost a file the build needed, after Bazel's own retries.
const REMOTE_CACHE_EVICTED: i32 = 39;

/// Bazel's exit code for a build that failed; 3 is a test's.
const BUILD_FAILED: i32 = 1;

/// How Bazel names a file the remote cache no longer has.
const LOST: [&str; 3] = ["CacheNotFoundException", "Missing digest", "no longer available remotely"];

/// How a tool names a file that isn't there: libc's words, and Java's.
const NO_FILE: [&str; 2] = ["No such file or directory", "NoSuchFileException"];

/// Whether a command's exit code and stderr say that a file Bazel counted on is gone: Bazel's own words, or a failed action
/// whose tool found no file below `bazel-out/` or `external/`, which Bazel makes or fetches and the repository doesn't
/// hold. So it was in simee's build after its remote cache was emptied: `singlejar_local: ... open <a jar>: No such file or
/// directory`, exit code 1 (2026-12-28 14:16 UTC). An action that asks for such a file and doesn't declare it reads the
/// same: that costs one cold build, and the answer is still the code's.
pub(super) fn lost_input(exit: Option<i32>, stderr: &str) -> bool {
    match exit {
        Some(REMOTE_CACHE_EVICTED) => true,
        Some(BUILD_FAILED) => {
            let mut action_failed = false;
            stderr.lines().any(|line| {
                let error = line.starts_with("ERROR: ");
                action_failed |= error && line.contains(" failed: ");
                let lost = error && LOST.iter().any(|s| line.contains(s));
                lost || action_failed && NO_FILE.iter().any(|s| line.contains(s)) && names_an_output(line)
            })
        }
        _ => false,
    }
}

/// Whether a word of `line` is a path in `bazel-out/` or `external/`, from the execution root or below another directory.
fn names_an_output(line: &str) -> bool {
    line.split(|c: char| c.is_whitespace() || "'\"`()[]<>,;:=".contains(c)).any(|word| {
        ["bazel-out/", "external/"].iter().any(|dir| {
            word.match_indices(dir).any(|(at, _)| word.get(..at).is_some_and(|before| before.is_empty() || before.ends_with('/')))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTION: &str = "ERROR: /cache/src/app/BUILD.bazel:4:19: Merge into a single jar. failed: (Exit 1): singlejar_local failed: error \
                          executing JavaDeployJar command (from android_local_test rule target //app:tests_jvm)\n";

    #[test]
    fn a_file_bazel_counted_on_and_lost_is_told_from_the_codes_own_failures() {
        for lost in [
            "singlejar_local: src/tools/singlejar/input_jar.cc:31: Cannot open input jar bazel-out/k8-fastbuild/bin/app/a.jar: No such file or directory\n",
            "singlejar_local: mapped_file_posix.inc:42: open external/maven/a.jar:: No such file or directory\n",
            "cat: /home/job/.cache/bazel/_bazel_job/0a/execroot/_main/bazel-out/k8-opt/bin/a.txt: No such file or directory\n",
            "Exception in thread \"main\" java.nio.file.NoSuchFileException: bazel-out/k8-fastbuild/bin/a.dex\n",
            "java.io.FileNotFoundException: external/maven/a.jar (No such file or directory)\n",
        ] {
            assert!(lost_input(Some(1), &format!("{ACTION}{lost}")), "{lost}");
            assert!(!lost_input(Some(1), lost), "no action failed: {lost}");
            assert!(!lost_input(Some(3), &format!("{ACTION}{lost}")), "a test failed: {lost}");
            assert!(!lost_input(Some(0), &format!("{ACTION}{lost}")) && !lost_input(None, &format!("{ACTION}{lost}")), "{lost}");
        }
        assert!(lost_input(Some(39), ""), "Bazel's own exit code for it");
        assert!(lost_input(Some(1), "ERROR: app/BUILD:1:1: Exec failed due to IOException: Missing digest: 0a1b/12 for a.jar\n"));
    }

    #[test]
    fn other_failures_are_the_codes() {
        for other in [
            "",
            "app/Main.kt:3:5: error: unresolved reference: x\n",
            "cc1: fatal error: app/missing.h: No such file or directory\n",
            "cat: my-external/a.txt: No such file or directory\n",
            "app/a.cc:1: note: bazel-out/k8-fastbuild/bin/a.h is generated\n",
            "java failed: (Killed): external/rules_java/bin/java -Xmx8G\n",
            "    printed by a program: Missing digest\n",
        ] {
            assert!(!lost_input(Some(1), &format!("{ACTION}{other}")), "{other}");
        }
    }
}
