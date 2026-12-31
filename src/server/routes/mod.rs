//! Tenant route handlers. Organisation reads and administrator operations live
//! here; the F-019 auth handlers remain in `http.rs`.

pub mod admin;
pub mod channels;
pub mod claims;
pub mod coordination;
pub mod invitations;
pub mod lifecycle;
pub mod messages;
pub mod org;
pub mod retention;
pub mod reviews;
pub mod sessions;
pub mod shared_tasks;
pub mod transitions;
pub mod uploads;
