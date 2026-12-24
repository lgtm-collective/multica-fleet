//! What the controller does next for a machine: updates/restarts and pausing.
//! Pure decision logic; the reconcile loop gathers [`Observed`] and executes the [`Plan`].
//!
//! A changed pod template is never applied while tasks run, except after
//! `FLEET_MACHINE_UPDATE_WAIT`; then the daemon is drained first
//! (`POST /shutdown` through fleet-agent) and the StatefulSet applied right after: the pod's
//! termination grace period (`FLEET_MACHINE_DRAIN_TIMEOUT`) lets running tasks finish.
//! The cluster test (P0, check 3a) must confirm that the drained daemon keeps running tasks until done.

use std::time::Duration;

use api::MachinePhase;

/// What the controller saw.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Observed {
    /// The StatefulSet exists.
    pub exists: bool,
    /// Hash annotation of the StatefulSet's current pod template.
    pub running_hash: Option<String>,
    /// Restart request annotation of the StatefulSet's current pod template.
    pub running_restart: Option<String>,
    /// Current `spec.replicas` of the StatefulSet.
    pub replicas: i32,
    /// Ready pods of the StatefulSet.
    pub ready: i32,
    /// fleet-agent answered and the daemon answered `/health`.
    pub daemon_reachable: bool,
    /// Active tasks reported by the daemon; `None` if unknown.
    pub active_tasks: Option<i64>,
    /// A drain was already requested for the pending change.
    pub drain_requested: bool,
    /// How long an update has been waiting for the machine to become idle.
    pub waiting_for: Option<Duration>,
    /// How long the pod has been starting without becoming ready.
    pub starting_for: Option<Duration>,
    /// Another update may start now (`FLEET_MACHINE_MAX_PARALLEL_UPDATES`).
    pub update_slot_free: bool,
    /// The pod's `spec.overhead` differs from its RuntimeClass (fixed at pod creation): the pod
    /// must be recreated, but only while no task runs.
    pub overhead_outdated: bool,
    /// The account quota already reserves the new overhead, so a recreated pod is admitted.
    pub overhead_quota_ready: bool,
}

/// Inputs from the spec and installation.
#[derive(Clone, Debug, PartialEq)]
pub struct Wanted {
    pub hash: String,
    /// `Machine.spec.restartRequest`.
    pub restart: Option<String>,
    pub paused: bool,
    /// Stop now: skip the drain and let the controller force-delete the pod.
    pub force_stop: bool,
    pub update_wait: Duration,
    pub start_timeout: Duration,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub phase: MachinePhase,
    /// Apply the desired StatefulSet (new template and/or replicas).
    pub apply: bool,
    /// Ask the daemon to drain before applying.
    pub drain: bool,
    /// A change waits for the machine (shown as `pendingChanges`).
    pub pending: bool,
    /// Start counting the update wait now.
    pub start_waiting: bool,
    /// Delete the pod so the StatefulSet recreates it (with the RuntimeClass's current overhead).
    pub delete_pod: bool,
}

pub fn decide(o: &Observed, w: &Wanted) -> Plan {
    if !o.exists {
        let phase = if w.paused {
            MachinePhase::Paused
        } else {
            MachinePhase::Starting
        };
        return Plan {
            phase,
            apply: true,
            ..Default::default()
        };
    }
    let changed = o.running_hash.as_deref() != Some(w.hash.as_str());
    let idle = o.active_tasks == Some(0);
    let running = o.replicas > 0;

    if w.paused {
        if !running {
            return Plan {
                phase: MachinePhase::Paused,
                apply: changed,
                ..Default::default()
            };
        }
        // Pausing stops the pod: drain first, then scale to 0 (grace period lets tasks finish).
        // Force-stop (admin blocking an account) skips the drain and stops the pod immediately.
        return Plan {
            phase: if idle {
                MachinePhase::Paused
            } else {
                MachinePhase::Draining
            },
            apply: true,
            drain: !w.force_stop && o.daemon_reachable && !idle && !o.drain_requested,
            ..Default::default()
        };
    }

    if !running {
        // resume
        return Plan {
            phase: MachinePhase::Starting,
            apply: true,
            ..Default::default()
        };
    }

    if changed {
        // A pod that never became ready has nothing to protect: replace it right away.
        let not_serving = o.ready == 0 && !o.daemon_reachable;
        let timed_out = o.waiting_for.is_some_and(|d| d >= w.update_wait);
        // a user asked for a restart: no waiting for the machine to become idle
        let restart = w.restart.is_some() && w.restart != o.running_restart;
        let go = not_serving || idle || timed_out || restart;
        if go && o.update_slot_free {
            let drain = o.daemon_reachable && !idle && !o.drain_requested;
            return Plan {
                phase: if drain || o.drain_requested {
                    MachinePhase::Draining
                } else {
                    MachinePhase::Restarting
                },
                apply: true,
                drain,
                pending: true,
                ..Default::default()
            };
        }
        return Plan {
            phase: MachinePhase::UpdatePending,
            pending: true,
            start_waiting: o.waiting_for.is_none(),
            ..Default::default()
        };
    }

    if o.overhead_outdated {
        // Never interrupt a task for this: no drain, no update timeout. The pod template is
        // unchanged, so only deleting the pod makes the StatefulSet create one with the new
        // overhead.
        let not_serving = o.ready == 0 && !o.daemon_reachable;
        if (idle || not_serving) && o.update_slot_free && o.overhead_quota_ready {
            return Plan {
                phase: MachinePhase::Restarting,
                delete_pod: true,
                pending: true,
                ..Default::default()
            };
        }
        return Plan {
            phase: MachinePhase::UpdatePending,
            pending: true,
            ..Default::default()
        };
    }

    let phase = if o.ready > 0 && o.daemon_reachable {
        MachinePhase::Online
    } else if o.starting_for.is_some_and(|d| d >= w.start_timeout) {
        MachinePhase::Failed
    } else {
        MachinePhase::Starting
    };
    Plan {
        phase,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted() -> Wanted {
        Wanted {
            hash: "new".into(),
            restart: None,
            paused: false,
            force_stop: false,
            update_wait: Duration::from_secs(6 * 3600),
            start_timeout: Duration::from_secs(600),
        }
    }

    fn online(active: i64) -> Observed {
        Observed {
            exists: true,
            running_hash: Some("new".into()),
            replicas: 1,
            ready: 1,
            daemon_reachable: true,
            active_tasks: Some(active),
            update_slot_free: true,
            ..Default::default()
        }
    }

    fn changed(active: i64) -> Observed {
        Observed {
            running_hash: Some("old".into()),
            ..online(active)
        }
    }

    #[test]
    fn create_when_missing() {
        let p = decide(&Observed::default(), &wanted());
        assert_eq!((p.phase, p.apply), (MachinePhase::Starting, true));
        let p = decide(
            &Observed::default(),
            &Wanted {
                paused: true,
                ..wanted()
            },
        );
        assert_eq!((p.phase, p.apply), (MachinePhase::Paused, true));
    }

    #[test]
    fn steady_states() {
        assert_eq!(
            decide(&online(2), &wanted()),
            Plan {
                phase: MachinePhase::Online,
                ..Default::default()
            }
        );
        let starting = Observed {
            ready: 0,
            daemon_reachable: false,
            active_tasks: None,
            ..online(0)
        };
        assert_eq!(decide(&starting, &wanted()).phase, MachinePhase::Starting);
        let stuck = Observed {
            starting_for: Some(Duration::from_secs(601)),
            ..starting
        };
        assert_eq!(decide(&stuck, &wanted()).phase, MachinePhase::Failed);
    }

    #[test]
    fn update_waits_while_busy() {
        let p = decide(&changed(1), &wanted());
        assert_eq!(p.phase, MachinePhase::UpdatePending);
        assert!(p.pending && p.start_waiting && !p.apply && !p.drain);
        let p = decide(
            &Observed {
                waiting_for: Some(Duration::from_secs(60)),
                ..changed(1)
            },
            &wanted(),
        );
        assert!(!p.start_waiting && !p.apply);
    }

    #[test]
    fn update_applies_when_idle() {
        let p = decide(&changed(0), &wanted());
        assert_eq!(p.phase, MachinePhase::Restarting);
        assert!(p.apply && !p.drain);
    }

    #[test]
    fn restart_request_drains_and_restarts_without_waiting() {
        let w = Wanted {
            restart: Some("2026-12-20T10:00:00Z".into()),
            ..wanted()
        };
        let p = decide(&changed(2), &w);
        assert_eq!(p.phase, MachinePhase::Draining);
        assert!(p.apply && p.drain);
        // the running template already has this request: an ordinary change waits again
        let done = Observed {
            running_restart: w.restart.clone(),
            ..changed(2)
        };
        let p = decide(&done, &w);
        assert_eq!(p.phase, MachinePhase::UpdatePending);
        assert!(!p.apply);
    }

    #[test]
    fn update_drains_after_wait() {
        let timed_out = Observed {
            waiting_for: Some(Duration::from_secs(6 * 3600)),
            ..changed(2)
        };
        let p = decide(&timed_out, &wanted());
        assert_eq!(p.phase, MachinePhase::Draining);
        assert!(p.apply && p.drain);
        // drain only once
        let p = decide(
            &Observed {
                drain_requested: true,
                ..timed_out
            },
            &wanted(),
        );
        assert!(p.apply && !p.drain);
        assert_eq!(p.phase, MachinePhase::Draining);
        // while tasks run and the wait is not over, nothing happens
        let p = decide(&changed(2), &wanted());
        assert!(!p.apply && p.pending);
    }

    #[test]
    fn update_respects_parallel_limit() {
        let p = decide(
            &Observed {
                update_slot_free: false,
                ..changed(0)
            },
            &wanted(),
        );
        assert_eq!(p.phase, MachinePhase::UpdatePending);
        assert!(!p.apply);
    }

    #[test]
    fn broken_pod_is_replaced_at_once() {
        let broken = Observed {
            ready: 0,
            daemon_reachable: false,
            active_tasks: None,
            ..changed(0)
        };
        let p = decide(&broken, &wanted());
        assert!(p.apply && !p.drain);
    }

    #[test]
    fn unknown_task_count_blocks_whenidle() {
        let unknown = Observed {
            active_tasks: None,
            daemon_reachable: false,
            ..changed(0)
        };
        // ready pod but fleet-agent unreachable: wait (could be running tasks)
        let p = decide(&unknown, &wanted());
        assert_eq!(p.phase, MachinePhase::UpdatePending);
    }

    #[test]
    fn pause_and_resume() {
        let w = Wanted {
            paused: true,
            ..wanted()
        };
        let p = decide(&online(1), &w);
        assert_eq!(p.phase, MachinePhase::Draining);
        assert!(p.apply && p.drain);
        let p = decide(&online(0), &w);
        assert_eq!(p.phase, MachinePhase::Paused);
        assert!(p.apply && !p.drain);
        // force-stop skips the drain even with running tasks
        let p = decide(
            &online(1),
            &Wanted {
                force_stop: true,
                ..w.clone()
            },
        );
        assert_eq!(p.phase, MachinePhase::Draining);
        assert!(p.apply && !p.drain);
        let paused = Observed {
            replicas: 0,
            ready: 0,
            daemon_reachable: false,
            active_tasks: None,
            ..online(0)
        };
        assert_eq!(
            decide(&paused, &w),
            Plan {
                phase: MachinePhase::Paused,
                ..Default::default()
            }
        );
        let p = decide(&paused, &wanted());
        assert_eq!((p.phase, p.apply), (MachinePhase::Starting, true));
    }

    fn outdated(active: i64) -> Observed {
        Observed {
            overhead_outdated: true,
            overhead_quota_ready: true,
            ..online(active)
        }
    }

    #[test]
    fn outdated_overhead_recreates_an_idle_pod() {
        let p = decide(&outdated(0), &wanted());
        assert_eq!(
            p,
            Plan {
                phase: MachinePhase::Restarting,
                delete_pod: true,
                pending: true,
                ..Default::default()
            }
        );
    }

    #[test]
    fn outdated_overhead_never_interrupts_a_task() {
        let waiting = Plan {
            phase: MachinePhase::UpdatePending,
            pending: true,
            ..Default::default()
        };
        assert_eq!(decide(&outdated(1), &wanted()), waiting);
        // not even after the update wait, and no drain
        let long = Observed {
            waiting_for: Some(Duration::from_secs(7 * 3600)),
            ..outdated(1)
        };
        assert_eq!(decide(&long, &wanted()), waiting);
        // unknown task count
        let unknown = Observed {
            active_tasks: None,
            ..outdated(0)
        };
        assert_eq!(decide(&unknown, &wanted()), waiting);
        // idle, but the quota does not reserve the new overhead yet / no update slot
        let quota = Observed {
            overhead_quota_ready: false,
            ..outdated(0)
        };
        assert_eq!(decide(&quota, &wanted()), waiting);
        let slot = Observed {
            update_slot_free: false,
            ..outdated(0)
        };
        assert_eq!(decide(&slot, &wanted()), waiting);
        // the task ended: recreated
        assert!(decide(&outdated(0), &wanted()).delete_pod);
    }

    #[test]
    fn template_change_wins_over_outdated_overhead() {
        // applying the new template replaces the pod anyway (with the new overhead)
        let o = Observed {
            running_hash: Some("old".into()),
            ..outdated(0)
        };
        let p = decide(&o, &wanted());
        assert!(p.apply && !p.delete_pod);
        // a paused machine has no pod to recreate
        let paused = decide(
            &outdated(0),
            &Wanted {
                paused: true,
                ..wanted()
            },
        );
        assert!(!paused.delete_pod);
    }
}
