//! One explicitly selected task and one bounded, volatile summary per launch.
use crate::{domain::ErrorBody, session::Grant, task_memory};
use rusqlite::Connection;
use serde_json::{Value, json};

pub struct Capture {
    task_id: String,
    pending: Option<task_memory::Append>,
    latest_save: Option<Value>,
}

fn disabled() -> ErrorBody {
    ErrorBody::new(
        "capture_disabled",
        false,
        "Turn capture is off for this session. Use memory append to save immediately.",
    )
}

impl Capture {
    pub fn new(task_id: String) -> Self {
        Self {
            task_id,
            pending: None,
            latest_save: None,
        }
    }

    pub(crate) fn has_pending_for(&self, task: &str) -> bool {
        self.task_id == task && self.pending.is_some()
    }

    pub fn state(&self) -> Value {
        json!({
            "enabled": true, "task_id": self.task_id,
            "has_unsaved_summary": self.pending.is_some(),
            "latest_checkpoint": self.latest_save,
        })
    }

    pub fn stage(
        capture: Option<&mut Self>,
        journal: &Connection,
        grant: &Grant,
        mut input: task_memory::Append,
    ) -> Result<Value, ErrorBody> {
        let capture = capture.ok_or_else(disabled)?;
        if task_memory::id(&input.task_id)? != capture.task_id || input.kind != "progress" {
            return Err(ErrorBody::invalid_payload());
        }
        crate::task_lifecycle::require_writable(journal, &grant.channel_id, &capture.task_id)?;
        input.task_id.clone_from(&capture.task_id);
        input.operation_id = task_memory::id(&input.operation_id)?;
        if input.text.trim().is_empty() {
            return Err(ErrorBody::invalid_payload());
        }
        input.text.insert_str(0, "Turn checkpoint\n");
        input.validate()?;
        if let Some(pending) = &capture.pending
            && pending != &input
        {
            return Err(ErrorBody::new(
                "checkpoint_pending",
                false,
                "A summary is waiting for the Stop hook. Save urgent updates directly with memory append.",
            ));
        }
        capture.pending = Some(input);
        Ok(capture.state())
    }

    pub fn stop(
        capture: Option<&mut Self>,
        journal: &mut Connection,
        grant: &Grant,
    ) -> Result<Value, ErrorBody> {
        let Some(capture) = capture else {
            return Ok(json!({"enabled": false}));
        };
        if let Some(pending) = capture.pending.clone() {
            let receipt = task_memory::append(journal, grant, pending)?;
            capture.latest_save = Some(receipt);
            capture.pending = None;
        }
        Ok(capture.state())
    }
}
