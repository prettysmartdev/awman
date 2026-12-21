//! The Squad tab set as frontends see it (WI 0180).
//!
//! A Squad task run is an ordinary daemon-held workflow tab. These types link
//! a run to its tab and session and let a viewer pin the run it opened, so a
//! later run of the same task is never mistaken for it. Lookups go by run id
//! only: a task id alone names a task, not an execution. No field holds a
//! secret, a prompt or a path.
use crate::data::ids::{RunId, TabId, TaskId};
use crate::data::session::SessionId;
use serde::{Deserialize, Serialize};

/// Identity linking one task run to its daemon tab and session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquadRunTab {
    pub task_id: TaskId,
    pub task_name: String,
    pub run_id: RunId,
    pub tab_id: TabId,
    pub session_id: SessionId,
}

/// A viewer's or tab's pin on one run.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunPin {
    pub task_id: TaskId,
    pub run_id: RunId,
}

impl SquadRunTab {
    pub fn pin(&self) -> RunPin {
        RunPin {
            task_id: self.task_id.clone(),
            run_id: self.run_id.clone(),
        }
    }

    /// True only when the pin names this exact run of this task.
    pub fn is_pinned_by(&self, pin: &RunPin) -> bool {
        self.run_id == pin.run_id && self.task_id == pin.task_id
    }
}

/// The Squad tab set; frontends replace it wholesale when `revision` changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SquadTabSetWire {
    pub revision: u64,
    pub dashboard_tab: TabId,
    /// Run tabs in start order.
    #[serde(default)]
    pub runs: Vec<SquadRunTab>,
    /// Bumped whenever task-store data the dashboard shows changes.
    #[serde(default)]
    pub dashboard_revision: u64,
}

impl SquadTabSetWire {
    /// The tab of the pinned run. Never matches another run of the same task.
    pub fn tab_for(&self, pin: &RunPin) -> Option<&SquadRunTab> {
        self.runs.iter().find(|run| run.is_pinned_by(pin))
    }

    pub fn run_for_tab(&self, tab: &TabId) -> Option<&SquadRunTab> {
        self.runs.iter().find(|run| &run.tab_id == tab)
    }

    /// Dashboard first, then runs in start order.
    pub fn tab_order(&self) -> Vec<TabId> {
        std::iter::once(self.dashboard_tab.clone())
            .chain(self.runs.iter().map(|run| run.tab_id.clone()))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(task: &TaskId, name: &str) -> SquadRunTab {
        SquadRunTab {
            task_id: task.clone(),
            task_name: name.into(),
            run_id: RunId::new(),
            tab_id: TabId::new(),
            session_id: SessionId::new(),
        }
    }

    #[test]
    fn a_later_run_of_the_same_task_is_not_the_pinned_run() {
        let task = TaskId::new();
        let first = run(&task, "nightly");
        let second = run(&task, "nightly");
        let set = SquadTabSetWire {
            revision: 2,
            dashboard_tab: TabId::new(),
            runs: vec![first.clone(), second.clone()],
            dashboard_revision: 0,
        };
        let pin = first.pin();
        assert!(first.is_pinned_by(&pin));
        assert!(!second.is_pinned_by(&pin));
        assert_eq!(set.tab_for(&pin), Some(&first));
        let only_second = SquadTabSetWire {
            runs: vec![second],
            ..set
        };
        assert_eq!(only_second.tab_for(&pin), None);
    }

    #[test]
    fn pin_with_wrong_task_does_not_match() {
        let r = run(&TaskId::new(), "t");
        let pin = RunPin {
            task_id: TaskId::new(),
            run_id: r.run_id.clone(),
        };
        assert!(!r.is_pinned_by(&pin));
    }

    #[test]
    fn tab_order_is_dashboard_then_runs_and_tabs_resolve_to_runs() {
        let a = run(&TaskId::new(), "a");
        let b = run(&TaskId::new(), "b");
        let set = SquadTabSetWire {
            revision: 1,
            dashboard_tab: TabId::new(),
            runs: vec![a.clone(), b.clone()],
            dashboard_revision: 7,
        };
        assert_eq!(
            set.tab_order(),
            vec![
                set.dashboard_tab.clone(),
                a.tab_id.clone(),
                b.tab_id.clone()
            ]
        );
        assert_eq!(set.run_for_tab(&b.tab_id), Some(&b));
        assert_eq!(set.run_for_tab(&set.dashboard_tab), None);
    }

    #[test]
    fn wire_round_trips_and_older_payloads_parse() {
        let a = run(&TaskId::new(), "a");
        let set = SquadTabSetWire {
            revision: 3,
            dashboard_tab: TabId::new(),
            runs: vec![a],
            dashboard_revision: 9,
        };
        let json = serde_json::to_string(&set).unwrap();
        assert_eq!(serde_json::from_str::<SquadTabSetWire>(&json).unwrap(), set);
        let minimal = format!(
            r#"{{"revision":1,"dashboard_tab":"{}"}}"#,
            set.dashboard_tab.as_str()
        );
        let parsed: SquadTabSetWire = serde_json::from_str(&minimal).unwrap();
        assert!(parsed.runs.is_empty());
        assert_eq!(parsed.dashboard_revision, 0);
    }
}
