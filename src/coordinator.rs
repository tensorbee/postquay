//! Single-channel role history for the offline demo. Production uses stable agent IDs.
#[derive(Default)]
pub struct Coordination {
    changes: Vec<Change>,
}

pub struct Change {
    pub from: Option<String>,
    pub to: Option<String>,
    pub audience: Vec<String>,
    pub work_count: usize,
    pub acknowledged: bool,
}

pub fn label(agent: Option<&str>) -> String {
    agent.map_or_else(|| "unassigned".into(), |name| format!("@{name}"))
}

impl Coordination {
    pub fn current(&self) -> Option<&str> {
        self.latest()?.to.as_deref()
    }

    pub fn latest(&self) -> Option<&Change> {
        self.changes.last()
    }

    pub fn revision(&self) -> usize {
        self.changes.len()
    }

    pub fn change(
        &mut self,
        expected: usize,
        target: Option<String>,
        audience: Vec<String>,
        work_count: usize,
    ) -> Result<(), &'static str> {
        if self.revision() != expected {
            return Err("Coordinator changed. Reopen and review.");
        }
        if self.current() == target.as_deref() {
            return Err("Already in that state.");
        }
        if let Some(name) = &target
            && !audience.contains(name)
        {
            return Err("Choose an agent in this channel.");
        }
        self.changes.push(Change {
            from: self.current().map(str::to_owned),
            to: target,
            audience,
            work_count,
            acknowledged: false,
        });
        Ok(())
    }

    pub fn acknowledge(&mut self, revision: usize, actor: &str) -> Result<(), &'static str> {
        let event = revision
            .checked_sub(1)
            .and_then(|i| self.changes.get_mut(i))
            .ok_or("Unknown change.")?;
        if event.from.as_deref() != Some(actor) {
            return Err("Only the outgoing agent may acknowledge.");
        }
        // A delayed receipt only updates the old event. It never changes the holder.
        event.acknowledged = true;
        Ok(())
    }
}
