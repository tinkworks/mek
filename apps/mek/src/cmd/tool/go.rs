//! `mek tool go-format` and `go-test`: Go's own checks of the module in a directory.
//!
//! They are two functions because a later run may reuse gofmt's answer: it only reads the files, takes no configuration
//! and runs nothing. `go test` runs the repository's code, and what a test reads can't be named.

use std::path::Path;

use super::{parallel, walk};

/// Runs one command in `root` and prints what it said: whether it passed, and that.
fn one(root: &Path, argv: &[&str]) -> anyhow::Result<(bool, String)> {
    let ran = parallel(root, vec![argv.iter().map(|w| (*w).to_owned()).collect()])?;
    let (passed, said) = ran.into_iter().next().unwrap_or_default();
    println!("== {}", argv.join(" "));
    print!("{said}");
    Ok((passed, said))
}

/// 0 when gofmt would change nothing, 1 when it would (its diff is printed) or can't read a file, 2 without a Go file.
/// Vendored and generated files count, as for `gofmt -l .`.
pub(super) fn format(root: &Path) -> anyhow::Result<i32> {
    let mut any = false;
    walk(root, root, &mut |path| any |= Path::new(path).extension().is_some_and(|e| e == "go"))?;
    if !any {
        println!("mek tool go-format: no Go file here");
        return Ok(2);
    }
    // gofmt's exit code says nothing of a difference: what it prints does.
    let (passed, said) = one(root, &["gofmt", "-d", "."])?;
    Ok(i32::from(!passed || !said.is_empty()))
}

/// 0 when vet and the tests pass, 1 when either fails, 2 when the module has no package: `go` only warns of that.
pub(super) fn test(root: &Path) -> anyhow::Result<i32> {
    let (listed, packages) = one(root, &["go", "list", "./..."])?;
    if !listed {
        return Ok(1);
    }
    if !packages.lines().any(|line| !line.starts_with("go: ")) {
        println!("mek tool go-test: no Go package here");
        return Ok(2);
    }
    let mut failed = Vec::new();
    for check in ["vet", "test"] {
        if !one(root, &["go", check, "./..."])?.0 {
            failed.push(check);
        }
    }
    if failed.is_empty() {
        return Ok(0);
    }
    println!("failed: go {}", failed.join(", go "));
    Ok(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_directory_without_go_is_no_pass() {
        let scratch = mek_testkit::Scratch::new("tool-go-format");
        std::fs::write(scratch.path().join("README.md"), "no Go").expect("write");
        assert_eq!(format(scratch.path()).expect("ran"), 2);
    }
}
