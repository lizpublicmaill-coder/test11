//! Snapshot-based undo/redo for project edits.
//!
//! Every mutating command records the project state *before* it changes
//! anything. Undo restores that snapshot and pushes the current state onto the
//! redo stack. Snapshots taken close together are folded into one step so a
//! slider drag or a burst of typing undoes as a single action.

use openflow_core::Project;
use std::time::{Duration, Instant};

/// How many undo steps to keep.
const MAX_STEPS: usize = 100;

/// Edits closer together than this become one undo step.
const COALESCE: Duration = Duration::from_millis(700);

#[derive(Default)]
pub struct History {
    undo: Vec<Project>,
    redo: Vec<Project>,
    last_record: Option<Instant>,
}

impl History {
    /// Remember `project` as the state to return to on undo.
    ///
    /// Call this right after locking the project and before mutating it.
    pub fn record(&mut self, project: &Project) {
        let now = Instant::now();
        // Keep the snapshot from the start of a rapid burst of edits, so the
        // whole burst undoes in one step.
        if let Some(last) = self.last_record {
            if now.duration_since(last) < COALESCE {
                self.last_record = Some(now);
                self.redo.clear();
                return;
            }
        }
        self.undo.push(project.clone());
        if self.undo.len() > MAX_STEPS {
            self.undo.remove(0);
        }
        self.redo.clear();
        self.last_record = Some(now);
    }

    /// Swap `current` for the newest undo snapshot.
    pub fn undo(&mut self, current: &Project) -> Option<Project> {
        let previous = self.undo.pop()?;
        self.redo.push(current.clone());
        self.last_record = None;
        Some(previous)
    }

    /// Re-apply the newest undone state.
    pub fn redo(&mut self, current: &Project) -> Option<Project> {
        let next = self.redo.pop()?;
        self.undo.push(current.clone());
        self.last_record = None;
        Some(next)
    }

    /// Forget everything. Used when a different project is created or loaded.
    pub fn clear(&mut self) {
        self.undo.clear();
        self.redo.clear();
        self.last_record = None;
    }
}
