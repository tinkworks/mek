//! Whether the kernel killed a process for want of memory while a job's command ran. All the job's log has of it is
//! "Killed", or nothing: on 2026-12-28 two of simee's Bazel builds lost a worker with only that word, so why is unknown.

/// How many processes the kernel has killed for want of memory since it started: `oom_kill` in Linux's `/proc/vmstat`.
/// `None` where there is no such count.
pub(super) fn kills() -> Option<u64> {
    parse(&std::fs::read_to_string("/proc/vmstat").ok()?)
}

fn parse(vmstat: &str) -> Option<u64> {
    vmstat.lines().find_map(|line| line.strip_prefix("oom_kill ")?.trim().parse().ok())
}

/// A line for the job's log when there were kills between the two counts. They are the whole machine's: on a runner's
/// host other work counts too, and so does a container that hit a limit of its own.
pub(super) fn line(before: Option<u64>, after: Option<u64>) -> Option<String> {
    let killed = after?.checked_sub(before?).filter(|killed| *killed > 0)?;
    let processes = if killed == 1 { "process" } else { "processes" };
    Some(format!("mek job: the kernel killed {killed} {processes} on this machine for want of memory while the command ran\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_kills_while_the_command_ran_are_said() {
        assert_eq!(parse("pgfault 12\noom_kill 3\noom_kill_other 9\n"), Some(3));
        assert_eq!(parse("pgfault 12\n"), None);
        assert_eq!(line(Some(3), Some(3)), None);
        assert_eq!(line(None, Some(3)), None);
        assert_eq!(line(Some(3), None), None);
        assert!(line(Some(3), Some(5)).is_some_and(|l| l.contains("killed 2 processes on")));
        assert!(line(Some(0), Some(1)).is_some_and(|l| l.contains("killed 1 process on")));
    }
}
