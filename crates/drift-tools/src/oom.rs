//! Whether the kernel killed something of ours because memory ran out.

/// Processes killed so far in this process's control group, where its commands run too. `None`
/// where that is not counted (other systems, cgroup v1).
pub fn kills() -> Option<u64> {
    let groups = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let own = groups.lines().find_map(|l| l.strip_prefix("0::"))?;
    let events = std::fs::read_to_string(format!("/sys/fs/cgroup{own}/memory.events")).ok()?;
    count(&events)
}

fn count(events: &str) -> Option<u64> {
    events.lines().find_map(|l| l.strip_prefix("oom_kill "))?.trim().parse().ok()
}

/// What to tell the model when the count rose while its command ran.
pub(crate) fn note(before: Option<u64>) -> Option<&'static str> {
    (kills()? > before?).then_some(
        "[drift] memory ran out while this command ran, and the system killed a process that \
         drift had started. Running it again as it is may end the same way: use less memory, or \
         run fewer things at once.",
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_kills_are_read_and_not_the_other_counters() {
        let events = "low 0\nhigh 0\nmax 7\noom 3\noom_kill 2\noom_group_kill 0\n";
        assert_eq!(super::count(events), Some(2));
        assert_eq!(super::count("low 0\n"), None);
        assert!(super::note(None).is_none());
    }
}
