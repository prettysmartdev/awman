//! Complete bounded job membership queries before interpreting process liveness.
use std::io;

pub(super) enum Snapshot {
    MoreData,
    List { assigned: usize, ids: Vec<u32> },
}

pub(super) fn read(
    mut query: impl FnMut(usize) -> io::Result<Snapshot>,
    mut wait: impl FnMut() -> bool,
) -> io::Result<Vec<u32>> {
    let mut capacity = 16;
    loop {
        let needed = match query(capacity)? {
            Snapshot::List { assigned, ids } => {
                if ids.len() > capacity {
                    return Err(io::Error::other("job returned more IDs than its buffer"));
                }
                if assigned <= ids.len() {
                    return Ok(ids);
                }
                if assigned <= capacity {
                    // A process can exit while Windows collects the list. More
                    // storage cannot resolve inconsistent counts that already
                    // fit. Wait for a complete query, never accept partial IDs.
                    if wait() {
                        continue;
                    }
                    return Err(io::Error::other(format!(
                        "owned job process list did not stabilize: assigned {assigned}, returned {}, capacity {capacity}",
                        ids.len()
                    )));
                }
                assigned
            }
            Snapshot::MoreData => capacity + 1,
        };
        if needed > 4096 {
            return Err(io::Error::other("owned job process list exceeds its bound"));
        }
        capacity = (capacity * 2).max(needed).min(4096);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    fn list(assigned: usize, ids: &[u32]) -> Snapshot {
        Snapshot::List {
            assigned,
            ids: ids.to_vec(),
        }
    }

    #[test]
    fn incomplete_exit_snapshot_cannot_hide_a_live_member() {
        let mut responses = VecDeque::from([list(1, &[]), list(1, &[42])]);
        let mut waits = 0;
        let ids = read(
            |capacity| {
                assert_eq!(capacity, 16);
                Ok(responses.pop_front().unwrap())
            },
            || {
                waits += 1;
                true
            },
        )
        .unwrap();
        assert_eq!(ids, [42]);
        assert_eq!(waits, 1);
    }

    #[test]
    fn exited_member_requires_a_complete_empty_snapshot() {
        let mut responses = VecDeque::from([list(1, &[]), list(0, &[])]);
        assert!(read(|_| Ok(responses.pop_front().unwrap()), || true)
            .unwrap()
            .is_empty());
        assert!(responses.is_empty());
    }

    #[test]
    fn permanently_partial_membership_fails_closed() {
        let error = read(|_| Ok(list(1, &[])), || false).unwrap_err();
        assert!(error
            .to_string()
            .contains("assigned 1, returned 0, capacity 16"));
    }

    #[test]
    fn truncation_grows_the_buffer_without_accepting_partial_ids() {
        let ids: Vec<u32> = (1..=17).collect();
        let mut calls = 0;
        assert_eq!(
            read(
                |capacity| {
                    calls += 1;
                    Ok(if capacity == 16 {
                        Snapshot::MoreData
                    } else {
                        list(17, &ids)
                    })
                },
                || panic!("capacity growth needs no settling delay")
            )
            .unwrap(),
            ids
        );
        assert_eq!(calls, 2);
    }

    #[test]
    fn oversized_and_unreadable_membership_fail_closed() {
        assert!(read(|_| Ok(list(4097, &[])), || true).is_err());
        assert!(read(|_| Ok(Snapshot::MoreData), || true).is_err());
        let error = read(
            |_| {
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "query refused",
                ))
            },
            || true,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
