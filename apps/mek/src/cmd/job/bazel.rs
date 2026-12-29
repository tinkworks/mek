//! A `bazel` job that failed on what its slot remembers, not on the code: Bazel's output base outlives a job, and says of
//! an output that only the remote cache holds that it is there. Once that cache has lost it (it was emptied, or evicted
//! it), every build on the slot that needs the file fails, until the output base is dropped (`super::room`).

#![deny(clippy::arithmetic_side_effects)]

/// Bazel's exit code when the remote cache lost a file the build needed, after Bazel's own retries.
const REMOTE_CACHE_EVICTED: i32 = 39;

/// Bazel's exit code when an action failed on reading or writing a file, among others one the remote cache lost.
const EXEC_IO_EXCEPTION: i32 = 36;

/// Bazel's exit code for a build that failed; 3 is a test's.
const BUILD_FAILED: i32 = 1;

/// How Bazel 9.3.3 says, with [`BUILD_FAILED`], that it lost a file and that building it again (`--rewind_lost_inputs`)
/// didn't help or was off.
const LOST: [&str; 4] = ["lost input too many times", "rewinding was ineffective", "Unexpected lost inputs", "Unexpected lost outputs"];

/// Whether a command's exit code and stderr say that a file Bazel counted on is gone: Bazel's own words, or a failed action
/// whose tool didn't find a file of `bazel-out/` or `external/`, which Bazel makes or fetches and the repository doesn't
/// hold. So it probably was in simee's build after its remote cache was emptied: `singlejar_local: ... open <a jar>:: No
/// such file or directory`, exit code 1 (2026-12-28 14:16 UTC; the posted log hides the path). An action that asks for such
/// a file and doesn't declare it reads the same: that costs one cold build, and the answer is still the code's.
pub(super) fn lost_input(exit: Option<i32>, stderr: &str) -> bool {
    match exit {
        Some(REMOTE_CACHE_EVICTED) => true,
        Some(EXEC_IO_EXCEPTION) => stderr.contains("Missing digest: "),
        Some(BUILD_FAILED) => {
            let mut action_failed = false;
            stderr.lines().any(|line| {
                let error = line.starts_with("ERROR: ");
                action_failed |= error && line.contains(" failed: ");
                error && LOST.iter().any(|s| line.contains(s)) || action_failed && missing(line).is_some_and(is_output)
            })
        }
        _ => false,
    }
}

/// Whether a failed Bazel command says that a file system is full: itself (`ERROR: ... (No space left on device)`) or the
/// tool of an action. A test may print the words as well, so the volume's free space is asked too
/// (`super::room::drop_for_build`).
pub(super) fn out_of_room(exit: Option<i32>, stderr: &str) -> bool {
    exit.is_some_and(|code| code != 0) && stderr.contains("No space left on device")
}

/// The file a tool's line says isn't there: what stands right before libc's words, or right after Java's, and after
/// libc's as Python prints them. Another path on the line, as of the file that includes the missing one, isn't it.
fn missing(line: &str) -> Option<&str> {
    let quoted = |c: char| c.is_whitespace() || "'\"`()".contains(c);
    let after = ["NoSuchFileException: ", "No such file or directory: "].iter().find_map(|words| line.split_once(words));
    if let Some((_, after)) = after {
        return after.split(quoted).find(|word| !word.is_empty());
    }
    let (before, _) = line.split_once("No such file or directory")?;
    before.trim_end_matches(|c: char| quoted(c) || c == ':').rsplit(quoted).next()
}

/// Whether `path` is in `bazel-out/` or `external/`, from the execution root or below another directory.
fn is_output(path: &str) -> bool {
    ["bazel-out/", "external/"]
        .iter()
        .any(|dir| path.match_indices(dir).any(|(at, _)| path.get(..at).is_some_and(|before| before.is_empty() || before.ends_with('/'))))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACTION: &str = "ERROR: /cache/src/app/BUILD.bazel:4:19: Merge into a single jar. failed: (Exit 1): singlejar_local failed: error \
                          executing JavaDeployJar command (from android_local_test rule target //app:tests_jvm)\n";

    #[test]
    fn a_full_disk_is_heard_from_bazel_and_from_an_actions_tool() {
        for full in [
            "ERROR: app/BUILD:1:1: Dexing failed: I/O exception during sandboxed execution: /cache/a (No space left on device)\n",
            "singlejar_local: output_jar.cc:9: write: No space left on device\n",
        ] {
            assert!(out_of_room(Some(1), full) && out_of_room(Some(36), full), "{full}");
            assert!(!out_of_room(Some(0), full) && !out_of_room(None, full), "{full}");
        }
        assert!(!out_of_room(Some(1), ACTION));
    }

    #[test]
    fn a_file_bazel_counted_on_and_lost_is_told_from_the_codes_own_failures() {
        for lost in [
            "singlejar_local: src/tools/singlejar/input_jar.cc:31: Cannot open input jar bazel-out/k8-fastbuild/bin/app/a.jar: No such file or directory\n",
            "singlejar_local: mapped_file_posix.inc:42: open external/maven/a.jar:: No such file or directory\n",
            "cat: /home/job/.cache/bazel/_bazel_job/0a/execroot/_main/bazel-out/k8-opt/bin/a.txt: No such file or directory\n",
            "Exception in thread \"main\" java.nio.file.NoSuchFileException: bazel-out/k8-fastbuild/bin/a.dex\n",
            "FileNotFoundError: [Errno 2] No such file or directory: 'bazel-out/k8-fastbuild/bin/a.txt'\n",
            "java.io.FileNotFoundException: external/maven/a.jar (No such file or directory)\n",
        ] {
            assert!(lost_input(Some(1), &format!("{ACTION}{lost}")), "{lost}");
            assert!(!lost_input(Some(1), lost), "no action failed: {lost}");
            assert!(!lost_input(Some(3), &format!("{ACTION}{lost}")), "a test failed: {lost}");
            assert!(!lost_input(Some(0), &format!("{ACTION}{lost}")) && !lost_input(None, &format!("{ACTION}{lost}")), "{lost}");
        }
        assert!(lost_input(Some(39), ""), "Bazel's own exit code for it");
        let digest =
            "ERROR: app/BUILD:1:1: Exec failed due to IOException: Multiple errors during bulk transfer:\nMissing digest: 0a1b/12\n";
        assert!(lost_input(Some(36), digest) && !lost_input(Some(36), "ERROR: app/BUILD:1:1: Exec failed due to IOException: no\n"));
        for given_up in [
            "lost input too many times (#21) for the same action. lostInput: a.jar",
            "Lost output a.jar (digest 0a1b/12), and rewinding was ineffective after 20 attempts.",
            "Unexpected lost inputs (pass --rewind_lost_inputs to enable recovery): a.jar",
        ] {
            assert!(lost_input(Some(1), &format!("ERROR: app/BUILD:1:1: {given_up}\n")), "{given_up}");
            assert!(!lost_input(Some(1), given_up), "a program's own words: {given_up}");
        }
    }

    #[test]
    fn other_failures_are_the_codes() {
        for other in [
            "",
            "app/Main.kt:3:5: error: unresolved reference: x\n",
            "cc1: fatal error: app/missing.h: No such file or directory\n",
            "cat: my-external/a.txt: No such file or directory\n",
            "app/a.cc:1: note: bazel-out/k8-fastbuild/bin/a.h is generated\n",
            "bazel-out/k8-fastbuild/bin/app/gen.h:3:10: fatal error: missing.h: No such file or directory\n",
            "external/foo/a.cc:3:10: fatal error: x.h: No such file or directory\n",
            "bazel-out/k8-opt/bin/gen.sh: line 3: foo: No such file or directory\n",
            "java failed: (Killed): external/rules_java/bin/java -Xmx8G\n",
            "    printed by a program: Missing digest\n",
        ] {
            assert!(!lost_input(Some(1), &format!("{ACTION}{other}")), "{other}");
        }
    }
}
