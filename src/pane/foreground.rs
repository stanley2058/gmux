//! Name of the program running in the foreground of a pane.
//!
//! Panes hold only a cached value. The app refreshes the cache of the pane whose
//! name is on screen, so hidden panes cost nothing.

use std::sync::{mpsc, Arc, Mutex, OnceLock};

use crate::events::AppEvent;
use crate::platform::ForegroundLeaderIdentity;

#[derive(Default)]
struct CachedName {
    leader: Option<ForegroundLeaderIdentity>,
    name: Option<String>,
}

#[derive(Clone, Default)]
pub(super) struct ForegroundProcessName(Arc<Mutex<CachedName>>);

struct ResolveRequest {
    cache: ForegroundProcessName,
    shell_pid: u32,
    leader: ForegroundLeaderIdentity,
    events: tokio::sync::mpsc::Sender<AppEvent>,
}

impl ForegroundProcessName {
    pub(super) fn get(&self) -> Option<String> {
        self.0
            .try_lock()
            .ok()
            .and_then(|cached| cached.name.clone())
    }

    /// Checks whether another program took the foreground, and if so resolves
    /// its display name in the background. Returns true when the cached name
    /// already changed.
    pub(super) fn refresh(
        &self,
        shell_pid: u32,
        events: &tokio::sync::mpsc::Sender<AppEvent>,
    ) -> bool {
        let Some(leader) = crate::platform::foreground_leader_identity(shell_pid) else {
            return false;
        };
        let changed = {
            let Ok(mut cached) = self.0.lock() else {
                return false;
            };
            if cached.leader.as_ref() == Some(&leader) {
                return false;
            }
            cached.leader = Some(leader.clone());
            // The kernel name stands in until the first lookup finishes.
            let stand_in = cached.name.is_none() && leader.name.is_some();
            if stand_in {
                cached.name = leader.name.clone();
            }
            stand_in
        };
        resolve_in_background(ResolveRequest {
            cache: self.clone(),
            shell_pid,
            leader,
            events: events.clone(),
        });
        changed
    }

    fn store(&self, leader: &ForegroundLeaderIdentity, name: Option<String>) -> bool {
        let Ok(mut cached) = self.0.lock() else {
            return false;
        };
        if cached.leader.as_ref() != Some(leader) || cached.name == name {
            return false;
        }
        cached.name = name;
        true
    }
}

/// Reading a command line can block on the target's address space lock, so it
/// must not happen on the event loop. One thread serves every pane and sleeps
/// until the foreground program of a visible pane changes.
fn resolve_in_background(request: ResolveRequest) {
    static WORKER: OnceLock<Option<mpsc::Sender<ResolveRequest>>> = OnceLock::new();
    let worker = WORKER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<ResolveRequest>();
        std::thread::Builder::new()
            .name("gmux-fg-name".to_string())
            .spawn(move || {
                for request in rx {
                    let name = super::foreground_process_name(request.shell_pid);
                    if request.cache.store(&request.leader, name) {
                        let _ = request.events.try_send(AppEvent::ForegroundProgramChanged);
                    }
                }
            })
            .map_err(|err| tracing::warn!(err = %err, "failed to spawn foreground name thread"))
            .ok()
            .map(|_| tx)
    });
    if let Some(worker) = worker {
        let _ = worker.send(request);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leader(process_group_id: u32) -> ForegroundLeaderIdentity {
        ForegroundLeaderIdentity {
            process_group_id,
            start_time: Some(1),
            name: Some("comm".to_string()),
        }
    }

    #[test]
    fn late_lookup_does_not_replace_the_name_of_a_newer_program() {
        let cache = ForegroundProcessName::default();
        cache.0.lock().unwrap().leader = Some(leader(2));

        assert!(!cache.store(&leader(1), Some("old".to_string())));
        assert_eq!(cache.get(), None);
        assert!(cache.store(&leader(2), Some("new".to_string())));
        assert!(!cache.store(&leader(2), Some("new".to_string())));
        assert_eq!(cache.get().as_deref(), Some("new"));
    }
}
