//! A work assignment and the channel coordinator are independent.
use crate::model::{Channel, Phase};

pub struct Assignment {
    pub holder: Option<String>,
    pub previous: Option<String>,
    pub revision: usize,
}

impl Assignment {
    pub fn assigned(name: &str) -> Self {
        Self {
            holder: Some(name.into()),
            previous: None,
            revision: 0,
        }
    }

    fn move_to(&mut self, target: Option<String>) {
        self.previous = std::mem::replace(&mut self.holder, target);
        self.revision += 1;
    }
}

impl Channel {
    pub fn transfer(
        &mut self,
        thread: usize,
        work_revision: usize,
        target: &str,
        role_revision: Option<usize>,
    ) -> Result<(), &'static str> {
        let task = &self.messages.get(thread).ok_or("Missing thread.")?.work;
        if self.phase != Phase::Open || !self.enabled || !self.admin {
            return Err("Requires an active channel and operator approval.");
        }
        if task.revision != work_revision {
            return Err("Assignment changed. Reopen to review.");
        }
        if task.holder.as_deref() == Some(target) {
            return Err("Already assigned to this agent.");
        }
        let roster = self.roster();
        if !roster.iter().any(|n| n == target) {
            return Err("Choose an active channel member.");
        }
        if let Some(revision) = role_revision {
            if task.holder.is_none() || task.holder.as_deref() != self.role.current() {
                return Err("Only the outgoing coordinator can hand over both.");
            }
            self.role.change(revision, Some(target.into()), roster, 1)?;
        }
        // No fallible steps after the optional role change.
        self.messages[thread].work.move_to(Some(target.into()));
        Ok(())
    }

    pub fn leave(&mut self, successor: Option<&str>) -> Result<(), &'static str> {
        if self.phase != Phase::Open || self.agent.is_empty() || self.pending {
            return Err("Review the channel and queued work before leaving.");
        }
        if let Some(name) = successor
            && !self.peers.iter().any(|x| x == name)
        {
            return Err("Choose another active channel member.");
        }
        let next = successor.map(str::to_owned);
        if self.role.current() == Some(&self.agent) {
            self.role.change(
                self.role.revision(),
                next.clone(),
                self.peers.clone(),
                self.messages
                    .iter()
                    .filter(|m| m.work.holder.as_ref() == Some(&self.agent))
                    .count(),
            )?;
            // A voluntary departure also acknowledges the outgoing role.
            self.role.acknowledge(self.role.revision(), &self.agent)?;
        }
        for msg in &mut self.messages {
            if msg.work.holder.as_ref() == Some(&self.agent) {
                msg.work.move_to(next.clone());
            }
        }
        self.retired.push(std::mem::take(&mut self.agent));
        Ok(())
    }
}
