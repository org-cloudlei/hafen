//! A container's processes for `docker top`: containerd's `tasks.ListPids`, then the guest's
//! `/proc` entries of exactly those PIDs ([`Guest::list_processes`]), in requests of at most
//! [`MAX_LIST_PROCESSES`] PIDs. Every request is bounded and nothing is left running if the
//! caller gives up: dropping the future stops before the next request.

use std::time::Duration;

use hafen_containerd::Containerd;
use hafen_containerd::services::tasks::v1::ListPidsRequest;
use hafen_guest_api::MAX_LIST_PROCESSES;

use super::{Guest, convert};
use crate::containers::runtime::RuntimeError;
use crate::containers::top::ProcessTable;

/// Most processes `docker top` lists; a container with more is refused rather than read in
/// thousands of guest requests.
pub(super) const MAX_TOP_PROCESSES: usize = 8192;

/// The processes of container `id`'s task.
pub(super) async fn processes<G: Guest>(
    containerd: &Containerd,
    guest: &G,
    id: &str,
) -> Result<ProcessTable, RuntimeError> {
    // A read: retry across a reconnect.
    let listed = containerd
        .retry(|c| async move {
            c.tasks()
                .list_pids(ListPidsRequest {
                    container_id: id.to_owned(),
                })
                .await
        })
        .await
        .map_err(|status| convert(&status))?
        .into_inner()
        .processes;
    let pids = pid_list(listed.iter().map(|process| process.pid))?;
    let mut table = ProcessTable::default();
    for chunk in pids.chunks(MAX_LIST_PROCESSES) {
        let response = guest
            .list_processes(chunk.to_vec())
            .await
            .map_err(|error| RuntimeError::Failed(format!("cannot list the processes: {error}")))?;
        // Only what was asked for, whatever the guest answers.
        table.processes.extend(
            response
                .processes
                .into_iter()
                .filter(|process| chunk.contains(&process.pid)),
        );
        table.uptime = Duration::from_millis(response.uptime_ms);
        table.memory_total = response.memory_total_bytes;
    }
    Ok(table)
}

/// The task's PIDs, sorted and without duplicates (or 0), at most [`MAX_TOP_PROCESSES`].
fn pid_list(pids: impl Iterator<Item = u32>) -> Result<Vec<u32>, RuntimeError> {
    let mut pids: Vec<u32> = pids.filter(|pid| *pid != 0).collect();
    pids.sort_unstable();
    pids.dedup();
    if pids.len() > MAX_TOP_PROCESSES {
        return Err(RuntimeError::Failed(format!(
            "the container has {} processes, docker top lists at most {MAX_TOP_PROCESSES}",
            pids.len()
        )));
    }
    Ok(pids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_lists_are_sorted_unique_and_bounded() {
        assert_eq!(pid_list([9, 0, 3, 9, 1].into_iter()), Ok(vec![1, 3, 9]));
        let limit = u32::try_from(MAX_TOP_PROCESSES).expect("fits");
        assert_eq!(
            pid_list(1..=limit).map(|pids| pids.len()),
            Ok(MAX_TOP_PROCESSES)
        );
        assert!(matches!(
            pid_list(1..=limit + 1),
            Err(RuntimeError::Failed(_))
        ));
    }
}
