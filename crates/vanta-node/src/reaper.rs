use rustix::process::{Pid, WaitOptions, getpid, set_child_subreaper, waitpid};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::signal::unix::{SignalKind, signal};
use tokio::task::JoinHandle;

const GRACE: Duration = Duration::from_secs(2);
const SETTLE: Duration = Duration::from_millis(500);

const IDLE_SCAN: Duration = Duration::from_secs(30);

pub(crate) fn spawn() -> JoinHandle<()> {
    if getpid().as_raw_nonzero().get() != 1
        && let Err(error) = set_child_subreaper(Some(getpid()))
    {
        tracing::warn!(%error, "not PID 1, and orphans cannot be adopted");
    }
    tokio::spawn(async {
        let mut child_exits = signal(SignalKind::child())
            .inspect_err(|error| tracing::warn!(%error, "no SIGCHLD; polling for zombies"))
            .ok();
        let mut zombies = HashMap::new();
        loop {
            let wait = if zombies.is_empty() {
                IDLE_SCAN
            } else {
                SETTLE
            };
            match &mut child_exits {
                Some(exits) if zombies.is_empty() => {
                    tokio::select! {
                        _ = exits.recv() => {}
                        () = tokio::time::sleep(wait) => {}
                    }
                }
                _ => tokio::time::sleep(wait.min(GRACE)).await,
            }
            let known = std::mem::take(&mut zombies);
            match tokio::task::spawn_blocking(|| scan(known)).await {
                Ok(left) => zombies = left,
                Err(error) => tracing::warn!(%error, "zombie scan failed"),
            }
        }
    })
}

fn scan(known: HashMap<i32, Instant>) -> HashMap<i32, Instant> {
    let now = Instant::now();
    let mut left = HashMap::new();
    for pid in zombie_children() {
        let since = known.get(&pid).copied().unwrap_or(now);
        if now.duration_since(since) < GRACE {
            left.insert(pid, since);
            continue;
        }

        match waitpid(Pid::from_raw(pid), WaitOptions::NOHANG) {
            Ok(Some(_)) => tracing::debug!(pid, "reaped an orphan"),
            Ok(None) => {}
            Err(error) => tracing::debug!(pid, %error, "zombie was already gone"),
        }
    }
    left
}

fn zombie_children() -> Vec<i32> {
    let own = getpid().as_raw_nonzero().get();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse::<i32>().ok())
        .filter(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .is_ok_and(|stat| is_zombie_of(&stat, own))
        })
        .collect()
}

fn is_zombie_of(stat: &str, parent: i32) -> bool {
    let Some((_, fields)) = stat.rsplit_once(')') else {
        return false;
    };
    let mut fields = fields.split_whitespace();
    fields.next() == Some("Z") && fields.next().and_then(|id| id.parse().ok()) == Some(parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zombies_are_read_past_hostile_names() {
        assert!(is_zombie_of("12 (sh) Z 1 12 12 0", 1));
        assert!(is_zombie_of("12 (a) S 9 () Z 1 12", 1));
        assert!(!is_zombie_of("12 (sh) S 1 12", 1));
        assert!(!is_zombie_of("12 (sh) Z 7 12", 1));
        assert!(!is_zombie_of("", 1));
    }
}
