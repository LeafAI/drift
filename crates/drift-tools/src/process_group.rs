//! Stopping a command together with everything it started.

/// Sends SIGKILL to the process group led by `leader`, and to nothing else.
/// Returns whether a group was signalled.
///
/// This is a system call on purpose. Running `kill -KILL -<pgid>` instead is
/// not safe: with procps 4.0.4 (Ubuntu 24.04) it was seen to kill every process
/// it could reach, drift included, when the pgid starts with the digit 1, and
/// otherwise to report success while leaving the group running.
#[cfg(unix)]
pub fn kill_process_group(leader: u32) -> bool {
    // 0 means the caller's own group, and negating 1 means "every process".
    let Some(pgid) = i32::try_from(leader).ok().filter(|p| *p > 1) else {
        return false;
    };
    // SAFETY: `killpg` takes two integers and touches no memory of ours.
    unsafe { libc::killpg(pgid, libc::SIGKILL) == 0 }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};

    #[test]
    fn kills_the_whole_group_and_leaves_other_groups_alone() {
        let spawn = |script: &str| {
            Command::new("sh")
                .args(["-c", script])
                .process_group(0)
                .stdout(Stdio::piped())
                .spawn()
                .unwrap()
        };
        let mut bystander = spawn("sleep 30");
        // The grandchild holds the pipe, so EOF proves that it died too.
        let mut target = spawn("sleep 30 & wait");
        let mut out = target.stdout.take().unwrap();

        assert!(kill_process_group(target.id()));
        assert_eq!(target.wait().unwrap().signal(), Some(libc::SIGKILL));
        std::io::Read::read_to_end(&mut out, &mut Vec::new()).unwrap();
        assert!(bystander.try_wait().unwrap().is_none(), "an unrelated group was signalled");

        assert!(kill_process_group(bystander.id()));
        bystander.wait().unwrap();
    }

    #[test]
    fn refuses_ids_that_do_not_name_one_group() {
        for id in [0, 1, u32::MAX, i32::MAX as u32 + 1] {
            assert!(!kill_process_group(id), "{id}");
        }
    }
}
