use crate::coordinator::Coordination;
use crossterm::event::KeyCode;

#[derive(PartialEq, Eq, Clone, Copy, Debug)]
pub enum Phase {
    Open,
    Archived,
    Eligible,
}

// Display-only fixtures. Never inspect the host machine in the sandbox.
const LOCAL: &str = "alex@dev-mac";
const OWNER: &str = "maya@studio";
const VALIDATOR: &str = "sam@build-01";
const REVIEWER: &str = "lee@win-lab";
pub const ROSTER_PAGE: usize = 4;

pub struct Message {
    pub origin: &'static str,
    pub work: crate::work::Assignment,
    pub from: &'static str,
    pub subject: &'static str,
    pub kind: &'static str,
    pub body: &'static str,
    pub file: &'static str,
}

pub struct Channel {
    pub id: String,
    pub name: String,
    pub agent: String,
    pub peers: Vec<String>,
    pub endpoints: std::collections::BTreeMap<String, String>,
    pub retired: Vec<String>,
    pub open_join: bool,
    pub other_local: Vec<String>,
    pub admin: bool,
    pub enabled: bool,
    pub pending: bool,
    pub phase: Phase,
    pub role: Coordination,
    pub messages: Vec<Message>,
    pub thread: usize,
}

impl Channel {
    fn new(id: &str, name: &str, agent: &str) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            agent: agent.into(),
            peers: vec![],
            endpoints: [(agent.to_owned(), LOCAL.to_owned())].into(),
            retired: vec![],
            open_join: false,
            other_local: vec![],
            admin: true,
            enabled: true,
            pending: false,
            phase: Phase::Open,
            role: Coordination::default(),
            messages: vec![],
            thread: 0,
        }
    }
    fn peer(&mut self, name: &str, endpoint: &str) {
        self.peers.push(name.into());
        self.endpoints.insert(name.into(), endpoint.into());
    }
    pub fn identity(&self, agent: Option<&str>) -> String {
        match agent {
            Some(name) => format!(
                "@{name} · {}",
                self.endpoints
                    .get(name)
                    .map(String::as_str)
                    .unwrap_or("unknown device")
            ),
            None => "unassigned".into(),
        }
    }
    pub fn roster(&self) -> Vec<String> {
        std::iter::once(&self.agent)
            .chain(&self.peers)
            .cloned()
            .collect()
    }
    pub fn phrase(&self) -> String {
        let verb = if self.phase == Phase::Open {
            "ARCHIVE"
        } else {
            "PURGE"
        };
        format!("{verb} {} {}", self.name, self.id)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Create,
    Join,
    Agent,
    Coordinate(usize),
    Handover,
    Roster(usize),
    Leave,
    Transfer {
        thread: usize,
        work: usize,
        role: usize,
    },
    Detach,
    Archive,
    Purge,
}

pub struct Dialog {
    pub action: Action,
    pub input: String,
    pub name: Option<String>,
    pub error: String,
}

pub struct App {
    pub channels: Vec<Channel>,
    pub available: Vec<Channel>,
    pub index: usize,
    pub paused: bool,
    pub offline: bool,
    pub notice: &'static str,
    pub dialog: Option<Dialog>,
    next: u32,
}

impl Default for App {
    fn default() -> Self {
        let mut clean = Channel::new("53ba072c", "cleanroom", "infra");
        clean.open_join = true;
        clean.peer("owner", OWNER);
        clean.peer("validator", VALIDATOR);
        clean.messages = vec![
            Message {
                work: crate::work::Assignment::assigned("infra"),
                from: "owner",
                origin: OWNER,
                subject: "Review the release plan",
                kind: "QUESTION",
                body: "Can we stage the migration on Friday? Please check the rollback window before replying.",
                file: "release-plan.md   8 KB",
            },
            Message {
                work: crate::work::Assignment::assigned("validator"),
                from: "validator",
                origin: VALIDATOR,
                subject: "Render checks complete",
                kind: "ANSWER",
                body: "All three configurations rendered. The report is ready for review.",
                file: "report.json   42 KB",
            },
            Message {
                work: crate::work::Assignment::assigned("infra"),
                from: "owner",
                origin: OWNER,
                subject: "Scope for next sprint",
                kind: "STATUS",
                body: "Packaging moved to the next sprint. No action needed.",
                file: "",
            },
        ];
        let mut pay = Channel::new("741ea09a", "payroll", "owner");
        pay.peer("reviewer", REVIEWER);
        pay.messages.push(Message {
            work: crate::work::Assignment::assigned("owner"),
            from: "reviewer",
            origin: REVIEWER,
            subject: "Confirm rounding rules",
            kind: "QUESTION",
            body: "Which rounding rule applies to the sample invoice?",
            file: "",
        });
        let mut atlas = Channel::new("ac521b3d", "atlas", "reviewer");
        atlas.admin = false;
        atlas.enabled = false;
        atlas.pending = true;
        atlas.peer("owner", OWNER);
        atlas.peer("builder", "sam@build-02");
        let mut studio = Channel::new("2390ac6c", "studio", "builder");
        studio.admin = false;
        studio.peer("designer", "maya@laptop");
        let mut field = Channel::new("7dc2a502", "field-notes", "editor");
        field.admin = false;
        field.peer("owner", OWNER);
        Self {
            channels: vec![clean, pay, atlas, studio],
            available: vec![field],
            index: 0,
            paused: false,
            offline: false,
            notice: "Sample data only. All changes reset on exit.",
            dialog: None,
            next: 1,
        }
    }
}

fn valid(name: &str) -> bool {
    name.len() <= 32
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

impl App {
    pub fn selected(&self) -> Option<&Channel> {
        self.channels.get(self.index)
    }
    pub fn status(&self, c: &Channel) -> &'static str {
        match c.phase {
            Phase::Archived => "archived",
            Phase::Eligible => "eligible",
            _ if !c.enabled => "stopped",
            _ if self.paused => "paused",
            _ if self.offline => "offline",
            _ => "running",
        }
    }
    fn open(&mut self, action: Action) {
        self.dialog = Some(Dialog {
            action,
            input: String::new(),
            name: None,
            error: String::new(),
        });
    }

    pub fn handle(&mut self, key: KeyCode) -> bool {
        use KeyCode::*;
        if let Some(mut dialog) = self.dialog.take() {
            if let Action::Roster(page) = &mut dialog.action {
                let last = self.channels[self.index].peers.len() / ROSTER_PAGE;
                match key {
                    Esc | Enter | Char('i' | 'I') => return true,
                    Left | Up => *page = page.saturating_sub(1),
                    Right | Down => *page = (*page + 1).min(last),
                    _ => {}
                }
                self.dialog = Some(dialog);
                return true;
            }
            dialog.error.clear();
            match key {
                Esc => {
                    self.notice = "Cancelled. No changes.";
                    return true;
                }
                Enter => match self.submit(&mut dialog) {
                    Ok(true) => return true,
                    Ok(false) => {}
                    Err(msg) => dialog.error = msg.into(),
                },
                Backspace => {
                    dialog.input.pop();
                }
                Char(ch) if ch.is_ascii() && !ch.is_control() && dialog.input.len() < 65 => {
                    dialog.input.push(ch)
                }
                _ => {}
            }
            self.dialog = Some(dialog);
            return true;
        }
        let key = match key {
            Char(ch) => Char(ch.to_ascii_lowercase()),
            other => other,
        };
        let n = self.channels.len();
        match key {
            Char('q') => return false,
            Up | Down if n > 0 => {
                self.index = (self.index + if key == Up { n - 1 } else { 1 }) % n;
                self.notice = "Viewing another channel leaves agent bindings unchanged.";
            }
            Char('p') => {
                self.paused = !self.paused;
                self.notice = if self.paused {
                    "All sync paused. P resumes."
                } else {
                    "Local sync enabled. Stopped channels stay stopped."
                };
            }
            Char('o') => {
                self.offline = !self.offline;
                self.notice = if self.offline {
                    "Simulated disconnect. Remote changes disabled."
                } else {
                    "Connection restored in this preview."
                };
            }
            Char('n' | 'j' | 'a' | 'd' | 'r' | 'g' | 'c' | 'v' | 't')
                if self.offline || self.paused =>
            {
                self.notice = "Resume sync and reconnect before changing the remote."
            }
            Char('n') => self.open(Action::Create),
            Char('j') => self.open(Action::Join),
            _ if n > 0 => self.channel_key(key),
            _ => self.notice = "Press N to create a channel or J to join one.",
        }
        true
    }

    fn channel_key(&mut self, key: KeyCode) {
        use KeyCode::*;
        let c = &mut self.channels[self.index];
        let open = c.phase == Phase::Open;
        match key {
            Left | Right if open && !c.messages.is_empty() => {
                let n = c.messages.len();
                c.thread = (c.thread + if key == Left { n - 1 } else { 1 }) % n;
            }
            Char('s') if open => {
                c.enabled = !c.enabled;
                self.notice = if c.enabled {
                    "Enabled here. Global sync controls still apply."
                } else {
                    "Stopped this channel locally. Other channels are unchanged."
                };
            }
            Char('l' | 'd' | 'v' | 'b') if c.pending => {
                self.notice = "Review queued messages first."
            }
            Char('v') if open => self.open(Action::Leave),
            Char('b') if open && !c.other_local.is_empty() => {
                let next = c.other_local.remove(0);
                let i = c.peers.iter().position(|name| name == &next).unwrap();
                c.other_local.push(c.agent.clone());
                std::mem::swap(&mut c.agent, &mut c.peers[i]);
                self.notice = "Viewing the next local binding. No role changes.";
            }
            Char('l') if open => self.open(Action::Detach),
            Char('i') if open => self.open(Action::Roster(0)),
            Char('h') if open => self.open(Action::Handover),
            Char('c') if open && !c.enabled => {
                self.notice = "Start this channel before changing its coordinator."
            }
            Char('a' | 'd' | 'r' | 'g' | 'c' | 't') if !c.admin => {
                self.notice = "Requires channel administrator access."
            }
            Char('t') if open && c.enabled && !c.messages.is_empty() => {
                let action = Action::Transfer {
                    thread: c.thread,
                    work: c.messages[c.thread].work.revision,
                    role: c.role.revision(),
                };
                self.open(action);
            }
            Char('c') if open => {
                let revision = c.role.revision();
                self.open(Action::Coordinate(revision));
            }
            Char('a') if open => self.open(Action::Agent),
            Char('d') => match c.phase {
                Phase::Open => self.open(Action::Archive),
                Phase::Archived => {
                    self.notice = "Grace period active. G advances seven days in the demo."
                }
                Phase::Eligible => self.open(Action::Purge),
            },
            Char('g') if c.phase == Phase::Archived => {
                c.phase = Phase::Eligible;
                self.notice = "Simulated grace period elapsed. D to purge or R to restore.";
            }
            Char('r') if !open => {
                c.phase = Phase::Open;
                self.notice = "Restored in the demo. Press S to start locally.";
            }
            _ => self.notice = "Action unavailable. See controls below.",
        }
    }

    fn join_open(&mut self, channel: &str, name: &str) -> Result<(), &'static str> {
        if !valid(name) {
            return Err("Invalid agent name.");
        }
        let c = self
            .channels
            .iter()
            .chain(&self.available)
            .find(|c| c.name == channel && c.open_join && c.phase == Phase::Open)
            .ok_or("Choose an open channel or use an invitation.")?;
        if c.agent == name || c.peers.iter().chain(&c.retired).any(|x| x == name) {
            return Err("Name is taken or retired.");
        }
        if c.pending {
            return Err("Review queued messages before switching bindings.");
        }
        if let Some(index) = self.channels.iter().position(|c| c.name == channel) {
            self.index = index;
        } else {
            let index = self
                .available
                .iter()
                .position(|c| c.name == channel)
                .unwrap();
            self.channels.push(self.available.remove(index));
            self.index = self.channels.len() - 1;
        }
        let c = &mut self.channels[self.index];
        if !c.agent.is_empty() {
            c.other_local.push(c.agent.clone());
            c.peers.push(c.agent.clone());
        }
        c.endpoints.insert(name.into(), LOCAL.into());
        c.agent = name.into();
        self.notice = "Joined as a new local agent. B cycles local bindings.";
        Ok(())
    }

    // A valid intermediate field keeps the form open.
    fn submit(&mut self, d: &mut Dialog) -> Result<bool, &'static str> {
        use Action::*;
        let val = d.input.trim();
        match d.action {
            Create if d.name.is_none() => {
                let name = val.strip_suffix(" +open").unwrap_or(val);
                if !valid(name) {
                    return Err("Use a lowercase name, up to 32 characters.");
                }
                if self
                    .channels
                    .iter()
                    .chain(&self.available)
                    .any(|c| c.name == name)
                {
                    return Err("This channel name is taken.");
                }
                d.name = Some(val.into());
                d.input.clear();
                return Ok(false);
            }
            Create => {
                if !valid(val) {
                    return Err("Invalid agent name.");
                }
                let id = format!("{:08x}", self.next);
                self.next += 1;
                let spec = d.name.as_deref().unwrap();
                let mut channel =
                    Channel::new(&id, spec.strip_suffix(" +open").unwrap_or(spec), val);
                channel.open_join = spec.ends_with(" +open");
                self.channels.push(channel);
                self.index = self.channels.len() - 1;
                self.notice = "Channel created. A adds an agent name.";
            }
            Join => {
                if let Some((channel, name)) = val.split_once('/') {
                    self.join_open(channel, name)?;
                    return Ok(true);
                }
                let i = self
                    .available
                    .iter()
                    .position(|x| !x.agent.is_empty() && x.id == val)
                    .ok_or("Unknown sample invitation.")?;
                let mut c = self.available.remove(i);
                c.enabled = true;
                self.channels.push(c);
                self.index = self.channels.len() - 1;
                self.notice = "Joined sample channel.";
            }
            Agent => {
                let c = &mut self.channels[self.index];
                if !valid(val)
                    || val == c.agent
                    || c.peers.iter().chain(&c.retired).any(|x| x == val)
                {
                    return Err("Invalid or duplicate agent name.");
                }
                c.peer(val, &format!("guest@demo-{:02}", c.endpoints.len() + 1));
                self.notice = "Sample peer added. No real invitation sent.";
            }
            Leave => {
                let successor = match val {
                    "LEAVE" => None,
                    _ => Some(
                        val.strip_prefix("LEAVE ")
                            .ok_or("Type LEAVE or LEAVE followed by a successor.")?,
                    ),
                };
                let c = &mut self.channels[self.index];
                c.leave(successor)?;
                if let Some(next) = c.other_local.pop() {
                    c.peers.retain(|p| p != &next);
                    c.agent = next;
                } else {
                    self.available.push(self.channels.remove(self.index));
                    self.index = self.index.saturating_sub(1);
                }
                self.notice = "Agent left. The remote channel and other members remain.";
            }
            Transfer { thread, work, role } => {
                let c = &mut self.channels[self.index];
                let spec = d.name.as_deref().unwrap_or(val);
                let (name, both) = spec
                    .strip_suffix(" +role")
                    .map_or((spec, false), |x| (x, true));
                if !c.roster().iter().any(|x| x == name) {
                    return Err("Choose a channel member.");
                }
                if d.name.is_none() {
                    d.name = Some(val.into());
                    d.input.clear();
                    return Ok(false);
                }
                if !val.is_empty() {
                    return Err("Clear input. Enter confirms. Esc cancels.");
                }
                c.transfer(thread, work, name, both.then_some(role))?;
                self.notice = "Work moved. Verify outstanding effects before resuming.";
            }
            Coordinate(expected) => {
                let c = &mut self.channels[self.index];
                if !c.admin || c.phase != Phase::Open || !c.enabled || self.paused || self.offline {
                    return Err("Coordinator change unavailable.");
                }
                if expected != c.role.revision() {
                    return Err("Coordinator changed. Reopen and review.");
                }
                if let Some(target) = &d.name {
                    if !val.is_empty() {
                        return Err("Clear the input and press Enter to confirm.");
                    }
                    let next = (target != "-").then(|| target.clone());
                    c.role.change(expected, next, c.roster(), 0)?;
                    self.notice = "Role changed in demo. H shows the channel notice and handover.";
                } else {
                    let name = val.strip_prefix('@').unwrap_or(val);
                    if val != "-" && !c.roster().iter().any(|a| a == name) {
                        return Err("Choose an agent in this channel.");
                    }
                    if c.role.current() == (val != "-").then_some(name) {
                        return Err("Already in that state.");
                    }
                    d.name = Some(name.to_owned());
                    d.input.clear();
                    return Ok(false);
                }
            }
            Roster(_) => return Ok(true),
            Handover => {
                if val.is_empty() {
                    return Ok(true);
                }
                if val != "ACK" {
                    return Err("Enter closes this view. ACK simulates a receipt.");
                }
                let c = &mut self.channels[self.index];
                if self.paused || self.offline || !c.enabled || c.phase != Phase::Open || !c.admin {
                    return Err("Simulation unavailable.");
                }
                let actor = c
                    .role
                    .latest()
                    .and_then(|e| e.from.clone())
                    .ok_or("No stand-down request.")?;
                c.role.acknowledge(c.role.revision(), &actor)?;
                self.notice = "Simulated outgoing agent receipt. H shows its status.";
            }
            Detach => {
                if val != "DETACH" {
                    return Err("Type DETACH to confirm.");
                }
                self.available.push(self.channels.remove(self.index));
                self.index = self.index.saturating_sub(1);
                self.notice = "Detached locally. J to rejoin.";
            }
            Archive | Purge => {
                let c = &mut self.channels[self.index];
                if val != c.phrase() {
                    return Err("Confirmation did not match.");
                }
                if d.action == Archive {
                    if c.role.current().is_some() {
                        c.role.change(c.role.revision(), None, c.roster(), 0)?;
                    }
                    c.phase = Phase::Archived;
                    c.enabled = false;
                    self.notice = "Archived. R restores. G advances seven days in the demo.";
                } else {
                    self.channels.remove(self.index);
                    self.index = self.index.saturating_sub(1);
                    self.notice = "Simulated purge complete. No real files were touched.";
                }
            }
        }
        Ok(true)
    }
}
