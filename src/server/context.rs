//! Authenticated tenant context for the server (F-020).
//!
//! Every authenticated request pins exactly one organisation. `AuthContext`
//! carries the account, device, credential reference, expiry and a mandatory
//! `OrgContext`. There is no `Option<OrgContext>` and no org-less data route.
//! The organisation always comes from the access token row; body-supplied
//! `account_id`, `device_id`, `org_id`, `role` or `kind` is rejected before any
//! lookup.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgRole {
    Admin,
    Member,
}

impl OrgRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Member => "member",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "admin" => Some(Self::Admin),
            "member" => Some(Self::Member),
            _ => None,
        }
    }

    pub fn is_admin(self) -> bool {
        matches!(self, Self::Admin)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgKind {
    Human,
    Workload,
}

impl OrgKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Human => "human",
            Self::Workload => "workload",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "human" => Some(Self::Human),
            "workload" => Some(Self::Workload),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MembershipState {
    Active,
    Disabled,
    Removed,
}

impl MembershipState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabled => "disabled",
            Self::Removed => "removed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "disabled" => Some(Self::Disabled),
            "removed" => Some(Self::Removed),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgContext {
    pub org_id: String,
    pub name: String,
    pub role: OrgRole,
    pub kind: OrgKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthContext {
    pub account_id: String,
    pub device_id: String,
    /// The auth credential (refresh grant) that issued the access token. It is
    /// distinct from F-064's agent session identifier.
    pub credential_id: String,
    /// The SHA-256 of the bearer token that produced this context, when the
    /// context came from a real request. An open download rechecks its
    /// revocation row during the stream (S5-R8). Test contexts use `None`.
    pub token_hash: Option<[u8; 32]>,
    pub expires_at: String,
    pub org: OrgContext,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_documented_roles_kinds_and_states() {
        assert_eq!(OrgRole::parse("admin"), Some(OrgRole::Admin));
        assert_eq!(OrgRole::parse("member"), Some(OrgRole::Member));
        assert_eq!(OrgRole::parse("owner"), None);
        assert_eq!(OrgKind::parse("human"), Some(OrgKind::Human));
        assert_eq!(OrgKind::parse("workload"), Some(OrgKind::Workload));
        assert_eq!(OrgKind::parse("robot"), None);
        assert_eq!(
            MembershipState::parse("active"),
            Some(MembershipState::Active)
        );
        assert_eq!(
            MembershipState::parse("disabled"),
            Some(MembershipState::Disabled)
        );
        assert_eq!(
            MembershipState::parse("removed"),
            Some(MembershipState::Removed)
        );
        assert_eq!(MembershipState::parse("deleted"), None);
    }

    #[test]
    fn round_trips_the_string_forms() {
        for role in [OrgRole::Admin, OrgRole::Member] {
            assert_eq!(OrgRole::parse(role.as_str()), Some(role));
        }
        for kind in [OrgKind::Human, OrgKind::Workload] {
            assert_eq!(OrgKind::parse(kind.as_str()), Some(kind));
        }
        for state in [
            MembershipState::Active,
            MembershipState::Disabled,
            MembershipState::Removed,
        ] {
            assert_eq!(MembershipState::parse(state.as_str()), Some(state));
        }
    }
}
