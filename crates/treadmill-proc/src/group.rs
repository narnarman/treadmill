//! Signalling a process group and asking whether anything in it is alive.

use std::io;

use rustix::io::Errno;
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};

/// Sends `signal` to every process of the group. `Ok(false)` means the group
/// no longer exists.
pub(crate) fn signal_group(pgid: Pid, signal: Signal) -> io::Result<bool> {
    match kill_process_group(pgid, signal) {
        Ok(()) => Ok(true),
        Err(Errno::SRCH) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// True if the group has a member that is still running.
///
/// A killed process stays around as a zombie until its parent collects it,
/// and a zombie still counts as a group member for `kill`. Zombies hold no
/// resources and run no code, so they are not "alive" here.
pub(crate) fn group_has_live_members(pgid: Pid) -> bool {
    if matches!(test_kill_process_group(pgid), Err(Errno::SRCH)) {
        return false;
    }
    any_member_running(pgid)
}

/// True if the process is there and runs. One that has ended and waits to be
/// collected does not: the first process of a process id namespace gets
/// that far only after every other process of the namespace is gone.
pub(crate) fn is_running(pid: i32) -> bool {
    std::fs::read(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        parse_stat(&String::from_utf8_lossy(&stat))
            .is_none_or(|(state, _)| !matches!(state, 'Z' | 'X'))
    })
}

#[cfg(target_os = "linux")]
fn any_member_running(pgid: Pid) -> bool {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        // Without /proc there is no telling zombies from running processes.
        return true;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        // A process can vanish between the listing and the read.
        let Ok(stat) = std::fs::read(entry.path().join("stat")) else {
            continue;
        };
        if let Some((state, group)) = parse_stat(&String::from_utf8_lossy(&stat))
            && group == pgid.as_raw_pid()
            && !matches!(state, 'Z' | 'X')
        {
            return true;
        }
    }
    false
}

#[cfg(not(target_os = "linux"))]
fn any_member_running(_pgid: Pid) -> bool {
    true
}

/// Extracts the state and the process group from a `/proc/<pid>/stat` line:
/// `pid (comm) state ppid pgrp ...`. The command name can contain spaces and
/// parentheses, so the fixed fields are found after the last `)`.
fn parse_stat(stat: &str) -> Option<(char, i32)> {
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_ascii_whitespace();
    let state = fields.next()?.chars().next()?;
    let _parent = fields.next()?;
    let group = fields.next()?.parse().ok()?;
    Some((state, group))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_lines_are_parsed_past_awkward_command_names() {
        assert_eq!(
            parse_stat("1234 (sleep) S 1 1234 1234 0 -1 4194304"),
            Some(('S', 1234))
        );
        assert_eq!(parse_stat("77 (a b) c) (d) Z 5 42 42 0"), Some(('Z', 42)));
        assert_eq!(parse_stat("garbage"), None);
        assert_eq!(parse_stat("1 (x) S 1"), None);
    }

    #[test]
    fn this_process_group_is_alive_and_a_fresh_id_is_not() {
        let own = rustix::process::getpgrp();
        assert!(group_has_live_members(own));
        // The largest pid the kernel can hand out is far below this.
        let unused = Pid::from_raw(i32::MAX - 7).unwrap();
        assert!(!group_has_live_members(unused));
        assert!(!signal_group(unused, Signal::TERM).unwrap());
    }
}
