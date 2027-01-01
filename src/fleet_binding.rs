//! A server-issued role fence recorded with a locally approved channel binding.

use crate::{bindings::Context, domain::ErrorBody, ipc, names::is_valid_short_name, skills};
use serde_json::{Value, json};
use std::path::Path;
use uuid::Uuid;

#[derive(Clone, Debug)]
pub(crate) struct FleetBinding {
    pub project: String,
    pub role: String,
    pub epoch: i64,
    pub restore_epoch: String,
}

impl FleetBinding {
    pub fn from_context(context: &Context) -> Result<Option<Self>, ErrorBody> {
        if context.remote_channel_id.is_none() {
            return Ok(None);
        }
        read(Path::new(&context.root), &context.binding)
    }

    pub fn fence(&self) -> Value {
        json!({"role": self.role, "lease_epoch": self.epoch, "restore_epoch": self.restore_epoch})
    }

    pub fn request(&self, mut operation: Value) -> Value {
        operation["fence"] = self.fence();
        json!({"action": "mobility", "project": self.project, "operation": operation})
    }
}

pub(crate) fn read(root: &Path, binding_id: &str) -> Result<Option<FleetBinding>, ErrorBody> {
    let path = root.join(".postquay").join("fleet-binding.json");
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_file() && metadata.len() <= 16 * 1024 => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        _ => return Err(invalid()),
    }
    ipc::refuse_reparse(&path, "fleet role binding").map_err(|_| invalid())?;
    let bytes = skills::read_target(&path)?.ok_or_else(invalid)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if value["binding_id"] != binding_id {
        return Ok(None);
    }
    let project = value["project"]
        .as_str()
        .filter(|name| is_valid_short_name(name))
        .ok_or_else(invalid)?;
    let role = value["role"]
        .as_str()
        .filter(|name| is_valid_short_name(name))
        .ok_or_else(invalid)?;
    let (epoch, restore_epoch) = match value["version"].as_u64() {
        Some(1) => (1, Uuid::nil().to_string()),
        Some(2) => (
            value["lease_epoch"]
                .as_i64()
                .filter(|epoch| *epoch >= 1)
                .ok_or_else(invalid)?,
            value["restore_epoch"]
                .as_str()
                .filter(|epoch| Uuid::parse_str(epoch).is_ok())
                .ok_or_else(invalid)?
                .to_owned(),
        ),
        _ => return Err(invalid()),
    };
    Ok(Some(FleetBinding {
        project: project.into(),
        role: role.into(),
        epoch,
        restore_epoch,
    }))
}

fn invalid() -> ErrorBody {
    ErrorBody::new(
        "invalid_fleet_binding",
        false,
        "The workspace fleet binding could not be verified.",
    )
}
