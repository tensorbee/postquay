//! CLI routing for local operators, server administrators and approved agents.

use crate::client::{self, ClientError};
use crate::domain::{self, Envelope, ErrorBody};
use crate::release;
use crate::self_update;
use crate::service;
use crate::session::{self, HandleError};
use crate::supervisor;
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;
use uuid::Uuid;

mod antigravity_acp;
mod console;
mod fleet;
mod fleet_audit;
mod fleet_mobility;
mod onboard;
mod operator_coordination;
mod operator_memory;
mod server_admin;
mod touched_paths;
mod workspace_setup;

const MAX_STDIN: usize = crate::contract::STDIN_BYTES;
const MAX_INVITATION: usize = 512;
const RESERVED_FIELDS: &[&str] = &[
    "version",
    "request_id",
    "command",
    "cwd",
    "session",
    "agent",
    "channel",
    "binding",
    "sender",
    "from",
];

enum ServiceCommand {
    Start,
    Run,
    Status,
    Inspect,
    State,
    Stop,
    Pause,
    Resume,
    InstallAtLogin,
    UninstallAtLogin,
}

enum ChannelCommand {
    Create {
        name: String,
        agent: String,
        profile: Option<String>,
        team_open: bool,
    },
    Join {
        profile: String,
        stdin: bool,
        yes: bool,
    },
    Leave {
        profile: String,
        channel: String,
        successor: Option<String>,
        yes: bool,
    },
    AccountLeave {
        profile: String,
        channel: String,
        transfer_admin_to: Option<String>,
        yes: bool,
    },
    /// Detach one remote channel locally (F-039/F-043).
    Detach {
        profile: String,
        channel: String,
        keep_held: bool,
        discard_pending: bool,
        export: Option<String>,
        remove_cache: bool,
        yes: bool,
    },
    /// Re-bind one detached remote channel locally (F-039/F-043).
    Reattach {
        profile: String,
        channel: String,
        root: Option<String>,
        agent: Option<String>,
        yes: bool,
    },
    /// Mint one archive or restore preview ticket (F-040).
    Preview {
        profile: String,
        channel: String,
        action: String,
    },
    /// Archive one channel with the preview ticket and typed phrase (F-040).
    Archive {
        profile: String,
        channel: String,
        ticket: String,
        confirm: Option<String>,
    },
    /// Restore one archived channel (F-040).
    Restore {
        profile: String,
        channel: String,
        ticket: String,
        confirm: Option<String>,
    },
    /// Request one purge job after the restore deadline (F-043).
    Purge {
        profile: String,
        channel: String,
        ticket: String,
        confirm: Option<String>,
    },
    /// Approve one purge ticket as a second administrator (F-043).
    PurgeApprove {
        profile: String,
        channel: String,
        ticket: String,
    },
    /// Read one channel's lifecycle status (F-040).
    Status {
        profile: String,
        channel: String,
    },
    ListAll,
    Start {
        name: String,
        profile: Option<String>,
        local: bool,
    },
    Stop {
        name: String,
        profile: Option<String>,
        local: bool,
    },
}

enum BackupCommand {
    Create {
        config: String,
        output: String,
        encrypt_to: Option<String>,
    },
    Restore {
        config: String,
        set: String,
        decrypt_with: Option<String>,
        deletions: Option<String>,
        no_independent_deletions: bool,
    },
    Deletions {
        config: String,
        out: String,
    },
}

enum JobCommand {
    /// Read one purge job's durable status (F-041).
    Status {
        profile: Option<String>,
        job_id: String,
    },
}

enum SkillsCommand {
    /// Show target paths, conflicts and diffs without writing anything (F-050).
    Plan {
        host: Option<String>,
        project: Option<String>,
    },
    /// Write the bundled skills into the selected host roots (F-050).
    Install {
        host: Option<String>,
        project: Option<String>,
        force: bool,
    },
    /// Rewrite only managed files whose bundled digest changed (F-050).
    Update {
        host: Option<String>,
        project: Option<String>,
        force: bool,
    },
    /// Remove only files whose digest still matches the manifest (F-050).
    Uninstall {
        host: Option<String>,
        project: Option<String>,
    },
}

/// One read-only legacy inspection command (F-053).
enum LegacyCommand {
    Inventory {
        share: String,
        channel_id: Option<String>,
    },
    Attach {
        share: String,
        role: String,
        channel: String,
        map: String,
    },
    Detach {
        channel: String,
    },
    Status {
        channel: Option<String>,
    },
    Import {
        share: String,
        channel: String,
        map: String,
        dry_run: bool,
    },
    Cutover {
        action: String,
        channel: String,
        out: Option<String>,
        accept_unresolved: Option<u64>,
    },
}

enum HistoryCommand {
    /// Preview retention eligibility for one channel (F-044).
    Preview {
        profile: Option<String>,
        channel: String,
        scope: String,
        before: Option<String>,
        older_than_seconds: Option<u64>,
        attachments_only: bool,
    },
    /// Apply one unexpired local preview (F-045), or request one authorised
    /// server trim from an unexpired server preview (F-046).
    Apply {
        preview_id: String,
        channel: Option<String>,
        profile: Option<String>,
        confirm: Option<String>,
    },
    /// Rehydrate one evicted thread from the server (F-045).
    Retrieve {
        profile: Option<String>,
        channel: String,
        thread: String,
    },
    /// Read one trim or purge job's durable status (F-046).
    Status {
        profile: Option<String>,
        job_id: String,
    },
    /// Cancel one trim job (F-046).
    Cancel {
        profile: Option<String>,
        job_id: String,
    },
    /// Enable, update or disable one local or server retention policy (F-048).
    Policy {
        profile: Option<String>,
        channel: String,
        scope: String,
        enabled: bool,
        /// Change the server policy that is there instead of granting a new one.
        update: bool,
        older_than_seconds: Option<u64>,
        interval_seconds: Option<u64>,
        max_batch_threads: Option<i64>,
        max_batch_bytes: Option<i64>,
        expires_in_seconds: Option<i64>,
        confirm: Option<String>,
    },
    /// Read one local or server retention policy and its estimate (F-048).
    PolicyStatus {
        profile: Option<String>,
        channel: String,
    },
}

/// The opt-in host wake surface (F-051). Both commands are operator-only.
enum WakeCommand {
    /// Read the per-binding wake state and bounded failure log.
    Status {
        binding: Option<String>,
        channel: Option<String>,
        profile: Option<String>,
    },
    /// Enable or disable one binding's fixed launcher.
    Configure {
        binding: String,
        enable: bool,
        disable: bool,
        host: Option<String>,
        launcher: Option<String>,
        launcher_args: Vec<String>,
        coalesce_seconds: Option<i64>,
        rate_limit_per_hour: Option<i64>,
        max_runtime_seconds: Option<i64>,
        yes: bool,
    },
}

enum Route {
    OperatorMemory {
        command: &'static str,
        input: operator_memory::Input,
    },
    ReviewExport {
        id: String,
        pass: i64,
    },
    AgentReviewList(Option<String>),
    Help,
    AgentContext,
    AgentSend(Vec<String>),
    AgentReply(Vec<String>),
    AgentResolve,
    AgentInbox {
        open: bool,
        limit: Option<usize>,
        cursor: Option<String>,
    },
    AgentWait {
        timeout_seconds: u64,
        after_seq: Option<i64>,
        heartbeat_seconds: Option<u64>,
    },
    AgentFleet(Value),
    FleetAudit(fleet_audit::Options),
    AgentFleetRequest(&'static str),
    AgentSyncCheckGit {
        repo: Option<String>,
        branch: Option<String>,
    },
    AgentChecklist {
        action: &'static str,
        item: Option<String>,
        all: bool,
        after: i64,
    },
    AgentHandoff {
        note: String,
        operation_id: String,
    },
    AgentBrief {
        markdown: bool,
        focus: Option<crate::focused_briefing::Focus>,
    },
    AgentDecision {
        action: Option<&'static str>,
        scope: Option<String>,
        active: bool,
        after: Option<i64>,
    },
    AgentThread {
        thread_id: String,
        cursor: Option<String>,
    },
    AgentReceipt(String),
    AgentMemoryMcp,
    AntigravityAcp(String, Vec<String>),
    AgentMemoryWrite(&'static str),
    AgentReviewShow(String, Option<i64>),
    AgentReviewMutation(&'static str),
    AgentMemoryResume {
        task_id: String,
        before: Option<i64>,
        focused: bool,
        review_id: Option<String>,
        view: crate::focused_briefing::View,
    },
    AgentMemoryList(Option<String>),
    AgentMemoryStop,
    AgentMemoryCaptureStatus,
    AgentBriefingStart(crate::startup_brief::Host),
    AgentSharedMemory {
        task: Option<String>,
        after: i64,
    },
    AgentAttachment(String, i64),
    AgentClaim(String, bool),
    AgentRenew(String, bool),
    AgentRelease(String, bool),
    AgentEffectRecord,
    AgentEffectResolve,
    AgentCoordination,
    AgentCoordinationGrant(String),
    AgentCoordinationPolicy(bool),
    AgentTransition(String, Option<String>),
    AgentTransitionPreview,
    AgentTransitionApply,
    OperatorCoordination(operator_coordination::Command),
    CoordinationDutyCreate {
        profile: String,
        channel: String,
        name: String,
        holder: Option<String>,
    },
    CoordinationOverridePreview {
        profile: String,
        channel: String,
        target: String,
        work: Vec<String>,
        duties: Vec<String>,
        include_coordinator: bool,
        handover_ref: Option<String>,
        reconcile_required: bool,
    },
    CoordinationOverride {
        profile: String,
        channel: String,
        preview_id: String,
        reason: String,
        confirm: String,
        reconcile_required: bool,
    },
    Service(ServiceCommand),
    ServeInit(crate::server::init::InitOptions),
    Serve {
        config: Option<String>,
        check: bool,
    },
    Channel(ChannelCommand),
    History(HistoryCommand),
    Wake(WakeCommand),
    Backup(BackupCommand),
    Job(JobCommand),
    Skills(SkillsCommand),
    Legacy(LegacyCommand),
    Bind {
        path: String,
        channel: String,
        agent: String,
        profile: Option<String>,
    },
    Roster {
        profile: Option<String>,
        channel: Option<String>,
    },
    SyncStatus {
        profile: Option<String>,
        channel: Option<String>,
    },
    SyncRepair {
        channel: String,
        profile: Option<String>,
    },
    SessionLaunch {
        binding: String,
        ttl_seconds: u64,
        capture_task: Option<String>,
        startup_brief: Option<crate::startup_brief::Settings>,
        program: String,
        args: Vec<String>,
    },
    SessionRevoke(String),
    SessionPauseCapture(String),
    Connect(onboard::ConnectOptions),
    Here(onboard::HereOptions),
    Web(onboard::WebOptions),
    Fleet(fleet::Options),
    FleetMobility(fleet_mobility::Options),
    Run {
        program: String,
        args: Vec<String>,
    },
    Server(server_admin::ServerOptions),
    ProfileLogout(String),
    ProfileList {
        all: bool,
    },
    DeviceSetLabel {
        profile: String,
        label: String,
    },
    AgentRename {
        profile: String,
        channel: String,
        agent_id: String,
        name: String,
        operation_id: String,
    },
    AgentAssign {
        profile: String,
        channel: String,
        agent_id: String,
        account_id: String,
        operation_id: String,
    },
    QueueList {
        channel: Option<String>,
        profile: Option<String>,
    },
    QueueDiscard(String),
    QueueResubmit(String),
    Doctor(DoctorOptions),
    Version {
        json: bool,
    },
    SelfVerify {
        options: release::VerifyOptions,
        json: bool,
    },
    SelfSnapshot(SelfSnapshotOptions),
    SelfUpdate {
        options: self_update::UpdateOptions,
        check: bool,
        yes: bool,
        json: bool,
    },
    SelfRollback {
        check: bool,
        yes: bool,
        json: bool,
    },
    SelfUpdateStatus {
        json: bool,
    },
    Uninstall(UninstallOptions),
    CommandHelp(String),
    Failure(ErrorBody),
}

struct DoctorOptions {
    json: bool,
    bundle: Option<String>,
    require_service: bool,
    setup: bool,
    harness: Option<String>,
}

#[derive(Debug, Default)]
struct SelfSnapshotOptions {
    out: Option<String>,
    json: bool,
}

#[derive(Debug, Default)]
struct UninstallOptions {
    yes: bool,
    purge_data: bool,
    json: bool,
}

pub fn run(args: Vec<String>) -> ExitCode {
    let inherited = session::inherited();
    let session = inherited.and_then(|session| session.capability.clone());
    match route(&args, inherited.is_some()) {
        Route::OperatorMemory { command, input } => operator_memory::run(command, input),
        Route::ReviewExport { id, pass } => review_export(&id, pass),
        Route::AgentReviewList(after) => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            service_result(service::task_memory(
                "review_list",
                session,
                serde_json::json!({"after":after}),
            ))
        }
        Route::Help => {
            print!("{}{}", banner(), help());
            ExitCode::SUCCESS
        }
        Route::AgentContext => agent_context(session.as_deref()),
        Route::AgentSend(attachments) => agent_message(session.as_deref(), "send", &attachments),
        Route::AgentReply(attachments) => agent_message(session.as_deref(), "reply", &attachments),
        Route::AgentResolve => agent_message(session.as_deref(), "resolve", &[]),
        Route::AgentInbox {
            open,
            limit,
            cursor,
        } => agent_inbox(session.as_deref(), open, limit, cursor.as_deref()),
        Route::AgentWait {
            timeout_seconds,
            after_seq,
            heartbeat_seconds,
        } => agent_wait(
            session.as_deref(),
            timeout_seconds,
            after_seq,
            heartbeat_seconds,
        ),
        Route::AgentDecision {
            action,
            scope,
            active,
            after,
        } => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            let input = match action {
                Some(action) => match stdin_payload() {
                    Ok(mut input) if input.get("action").is_none() => {
                        input["action"] = json!(action);
                        input
                    }
                    Ok(_) => return failure(ErrorBody::invalid_payload()),
                    Err(error) => return failure(error),
                },
                None => {
                    json!({"action": "list", "active": active, "after": after.unwrap_or_default()})
                }
            };
            service_result(service::fleet_agent(
                session,
                json!({
                    "kind": "decisions", "scope": scope, "input": input,
                }),
            ))
        }
        Route::AgentChecklist {
            action,
            item,
            all,
            after,
        } => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            let mut input = if action == "list" {
                json!({"all": all, "after": after})
            } else {
                match stdin_payload() {
                    Ok(input)
                        if input.get("action").is_none() && input.get("item_id").is_none() =>
                    {
                        input
                    }
                    Ok(_) => return failure(ErrorBody::invalid_payload()),
                    Err(error) => return failure(error),
                }
            };
            if let Some(item) = item {
                input["item_id"] = json!(item);
            }
            input["action"] = json!(action);
            service_result(service::fleet_agent(
                session,
                json!({"kind": "checklist", "input": input}),
            ))
        }
        Route::AgentHandoff { note, operation_id } => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            service_result(service::fleet_agent(
                session,
                json!({
                    "kind": "handoff", "input": {"note": note, "operation_id": operation_id},
                }),
            ))
        }
        Route::AgentBrief { markdown, focus } => agent_brief(session.as_deref(), markdown, focus),
        Route::AgentFleetRequest(kind) => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            match stdin_payload() {
                Ok(input) => service_result(service::fleet_agent(
                    session,
                    json!({"kind": kind, "input": input}),
                )),
                Err(error) => failure(error),
            }
        }
        Route::AgentSyncCheckGit { repo, branch } => {
            touched_paths::from_git(session.as_deref(), repo.as_deref(), branch.as_deref())
        }
        Route::FleetAudit(options) => fleet_audit::run(options),
        Route::AgentFleet(operation) => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            service_result(service::fleet_agent(session, operation))
        }
        Route::AgentThread { thread_id, cursor } => {
            agent_thread(session.as_deref(), &thread_id, cursor.as_deref())
        }
        Route::AgentReceipt(operation_id) => agent_receipt(session.as_deref(), &operation_id),
        Route::AgentMemoryMcp => agent_memory_mcp(session.as_deref()),
        Route::AntigravityAcp(program, args) => {
            antigravity_acp::run(session.as_deref(), &program, &args)
        }
        Route::AgentMemoryWrite(command) => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            match stdin_payload() {
                Ok(input) => service_result(service::task_memory(command, session, input)),
                Err(error) => failure(error),
            }
        }
        Route::AgentReviewMutation(kind) => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            match stdin_payload() {
                Ok(mut input) => {
                    let Some(action) = input
                        .get_mut("action")
                        .and_then(serde_json::Value::as_object_mut)
                    else {
                        return failure(ErrorBody::invalid_payload());
                    };
                    if action
                        .insert("kind".to_owned(), serde_json::json!(kind))
                        .is_some()
                    {
                        return failure(ErrorBody::invalid_payload());
                    }
                    service_result(service::task_memory("review_mutate", session, input))
                }
                Err(error) => failure(error),
            }
        }
        Route::AgentReviewShow(review_id, pass) => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            service_result(service::task_memory(
                "review_show",
                session,
                serde_json::json!({"review_id": review_id, "pass": pass}),
            ))
        }
        Route::AgentMemoryStop => agent_memory_stop(
            session.as_deref(),
            inherited.is_some_and(|session| session.unanswered),
        ),
        Route::AgentSharedMemory { task, after } => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            let result = service::task_memory(
                "memory_shared",
                session,
                serde_json::json!({
                    "task_id": task, "after": after,
                }),
            )
            .map(|value| crate::task_checkout::annotate_response(value, true));
            service_result(result)
        }
        Route::AgentBriefingStart(host) => crate::startup_brief::run(session.as_deref(), host),
        Route::AgentMemoryCaptureStatus => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            service_result(service::task_memory(
                "memory_capture_status",
                session,
                serde_json::json!({}),
            ))
        }
        Route::AgentMemoryList(after) => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            service_result(service::task_memory(
                "memory_list",
                session,
                serde_json::json!({"after": after}),
            ))
        }
        Route::AgentMemoryResume {
            task_id,
            before,
            focused,
            review_id,
            view,
        } => {
            let Some(session) = session.as_deref() else {
                return failure(no_session());
            };
            let mut input = json!({"task_id": task_id, "before": before});
            if focused || review_id.is_some() || view.requested() {
                input["focused"] = json!(true);
                input["review_id"] = json!(review_id);
                input["view"] = json!(view);
            }
            let result = service::task_memory("memory_resume", session, input)
                .map(|value| crate::task_checkout::annotate_response(value, false));
            service_result(result)
        }
        Route::AgentAttachment(message_id, file_id) => {
            agent_attachment(session.as_deref(), &message_id, file_id)
        }
        Route::AgentClaim(message_id, stdin) => agent_claim(session.as_deref(), &message_id, stdin),
        Route::AgentRenew(lease_id, stdin) => agent_renew(session.as_deref(), &lease_id, stdin),
        Route::AgentRelease(lease_id, stdin) => agent_release(session.as_deref(), &lease_id, stdin),
        Route::AgentEffectRecord => agent_effect(session.as_deref(), "effect_record"),
        Route::AgentEffectResolve => agent_effect(session.as_deref(), "effect_resolve"),
        Route::AgentCoordination => agent_coordination(session.as_deref()),
        Route::AgentCoordinationGrant(agent_id) => {
            agent_coordination_grant(session.as_deref(), &agent_id)
        }
        Route::AgentCoordinationPolicy(enabled) => {
            agent_coordination_policy(session.as_deref(), enabled)
        }
        Route::AgentTransition(action, event_id) => {
            agent_transition(session.as_deref(), &action, event_id.as_deref())
        }
        Route::AgentTransitionPreview => agent_transition_preview(session.as_deref()),
        Route::AgentTransitionApply => agent_transition_apply(session.as_deref()),
        Route::OperatorCoordination(command) => operator_coordination::run(command),
        Route::CoordinationDutyCreate {
            profile,
            channel,
            name,
            holder,
        } => service_result(service::coordination_duty_create(
            &profile,
            &channel,
            &name,
            holder.as_deref(),
        )),
        Route::CoordinationOverridePreview {
            profile,
            channel,
            target,
            work,
            duties,
            include_coordinator,
            handover_ref,
            reconcile_required,
        } => service_result(service::coordination_override_preview(
            &profile,
            &channel,
            &target,
            &work,
            &duties,
            include_coordinator,
            handover_ref.as_deref(),
            reconcile_required,
        )),
        Route::CoordinationOverride {
            profile,
            channel,
            preview_id,
            reason,
            confirm,
            reconcile_required,
        } => service_result(service::coordination_override(
            &profile,
            &channel,
            &preview_id,
            &reason,
            &confirm,
            reconcile_required,
        )),
        Route::Service(command) => service_command(command),
        Route::ServeInit(options) => crate::server::serve_init(options),
        Route::Serve { config, check } => match config {
            Some(config) if check => crate::server::check_config(&config),
            config => crate::server::serve(config.as_deref()),
        },
        Route::Channel(command) => channel_command(command),
        Route::History(command) => history_command(command),
        Route::Wake(command) => wake_command(command),
        Route::Backup(command) => backup_command(command),
        Route::Job(command) => job_command(command),
        Route::Skills(command) => skills_command(command),
        Route::Legacy(command) => legacy_command(command),
        Route::Bind {
            path,
            channel,
            agent,
            profile,
        } => bind_command(path, channel, agent, profile),
        Route::Roster { profile, channel } => roster_command(profile, channel),
        Route::SyncStatus { profile, channel } => sync_status_command(profile, channel),
        Route::SyncRepair { channel, profile } => sync_repair_command(&channel, profile),
        Route::SessionLaunch {
            binding,
            ttl_seconds,
            capture_task,
            startup_brief,
            program,
            args,
        } => session_launch(
            binding,
            ttl_seconds,
            program,
            args,
            true,
            None,
            (capture_task.as_deref(), startup_brief.as_ref()),
        ),
        Route::SessionPauseCapture(session_id) => {
            service_result(service::session_pause_capture(&session_id))
        }
        Route::SessionRevoke(session_id) => session_revoke(&session_id),
        Route::Connect(options) => onboard::connect(options),
        Route::Here(options) => onboard::here(options),
        Route::Web(options) => onboard::web(options),
        Route::Fleet(options) => fleet::run(options),
        Route::FleetMobility(options) => fleet_mobility::run(options),
        Route::Run { program, args } => onboard::run_agent(program, args),
        Route::Server(options) => server_admin::server(options),
        Route::ProfileLogout(profile) => profile_logout(profile),
        Route::ProfileList { all } => service_result(service::profile_list(all)),
        Route::DeviceSetLabel { profile, label } => {
            service_result(service::device_set_label(&profile, &label))
        }
        Route::AgentRename {
            profile,
            channel,
            agent_id,
            name,
            operation_id,
        } => service_result(service::agent_rename(
            &profile,
            &channel,
            &agent_id,
            &name,
            &operation_id,
        )),
        Route::AgentAssign {
            profile,
            channel,
            agent_id,
            account_id,
            operation_id,
        } => service_result(service::agent_assign(
            &profile,
            &channel,
            &agent_id,
            &account_id,
            &operation_id,
        )),
        Route::QueueList { channel, profile } => {
            service_result(service::queue_list(channel.as_deref(), profile.as_deref()))
        }
        Route::QueueDiscard(operation_id) => {
            let answer = service::queue_discard(&operation_id);
            if let Ok(value) = &answer
                && value["data"]["may_have_arrived"] == true
            {
                eprintln!(
                    "This message may have been delivered before you discarded it. Ask in the channel before you send it again."
                );
            }
            service_result(answer)
        }
        Route::QueueResubmit(operation_id) => {
            service_result(service::queue_resubmit(&operation_id))
        }
        Route::Doctor(options) => doctor_command(options),
        Route::Version { json } => version_command(json),
        Route::SelfVerify { options, json } => self_verify(options, json),
        Route::SelfSnapshot(options) => self_snapshot(options),
        Route::SelfUpdate {
            options,
            check,
            yes,
            json,
        } => self_update_command(options, check, yes, json),
        Route::SelfRollback { check, yes, json } => self_rollback_command(check, yes, json),
        Route::SelfUpdateStatus { json } => self_update_status_command(json),
        Route::Uninstall(options) => uninstall_command(options),
        Route::CommandHelp(command) => {
            print!("{}", command_help(&command));
            ExitCode::SUCCESS
        }
        Route::Failure(error) if error.code == "missing_command" && for_a_person() => {
            // A command without its subcommand shows what it offers.
            let shown = args.first().map(|first| command_help(first));
            match shown.filter(|text| !text.is_empty()) {
                Some(text) => print!("{text}"),
                None => println!(
                    "{}{}postquay --help lists every command.",
                    banner(),
                    short_help()
                ),
            }
            ExitCode::from(error.exit_code())
        }
        Route::Failure(error) => failure(error),
    }
}

/// What to do first. The whole list would push it off the screen.
fn short_help() -> &'static str {
    let help = help();
    help.split_once("All commands:")
        .map_or(help, |(short, _)| short)
}

/// The part of the help that is about one command. Empty when it has none.
fn command_help(command: &str) -> String {
    let usage = format!("  postquay {command}");
    let mut shown = String::new();
    let mut inside = false;
    for line in help().lines() {
        if line.starts_with("  postquay ") {
            let rest = line.strip_prefix(usage.as_str());
            inside = rest.is_some_and(|rest| rest.is_empty() || rest.starts_with(' '));
        } else if !line.starts_with("   ") {
            inside = false;
        }
        if inside {
            shown.push_str(line);
            shown.push('\n');
        }
    }
    shown
}

/// `--help` after a command of up to three words. What
/// follows `run PROGRAM` belongs to that program.
fn asked_for_help(args: &[String]) -> Option<String> {
    let (last, command) = args.split_last()?;
    if (last != "--help" && last != "-h") || !(1..=3).contains(&command.len()) {
        return None;
    }
    if command.len() >= 2 && command[0] == "run" {
        return None;
    }
    let command = command.join(" ");
    (!command_help(&command).is_empty()).then_some(command)
}

/// Show the logo only when an interactive terminal has room for it.
fn banner() -> String {
    let plain = !io::stdout().is_terminal()
        || std::env::var_os("NO_COLOR").is_some_and(|value| !value.is_empty())
        || std::env::var("TERM").map_or(true, |term| term == "dumb")
        || console::width().is_none_or(|columns| columns < 72);
    if plain {
        String::new()
    } else {
        format!("\n{}\n", include_str!("banner.txt"))
    }
}

fn route(args: &[String], has_session: bool) -> Route {
    match args {
        [] => Route::Failure(ErrorBody::missing_command()),
        [arg] if arg == "--help" || arg == "-h" => Route::Help,
        [arg] if arg == "--version" => Route::Version { json: false },
        [first, second] if first == "--version" && second == "--json" => {
            Route::Version { json: true }
        }
        [first, ..]
            if has_session
                && matches!(
                    first.as_str(),
                    "review"
                        | "task"
                        | "preferences"
                        | "service"
                        | "serve"
                        | "channel"
                        | "bind"
                        | "roster"
                        | "sync"
                        | "session"
                        | "login"
                        | "connect"
                        | "here"
                        | "run"
                        | "web"
                        | "server"
                        | "profile"
                        | "queue"
                        | "backup"
                        | "device"
                        | "job"
                        | "history"
                        | "coordination"
                        | "fleet"
                        | "search"
                        | "thread"
                        | "project"
                        | "skills"
                        | "wake"
                        | "legacy"
                        | "doctor"
                        | "self"
                        | "uninstall"
                ) =>
        {
            Route::Failure(ErrorBody::operator_forbidden())
        }
        [_, ..] if asked_for_help(args).is_some() => {
            Route::CommandHelp(asked_for_help(args).unwrap_or_default())
        }
        [first, ..] if matches!(first.as_str(), "tui" | "demo") => Route::Failure(ErrorBody::new(
            "unsupported_command",
            false,
            "Open remote channels with postquay web or inspect this device with postquay service inspect. Run postquay --help for task and review commands.",
        )),
        [first, second, args @ ..] if first == "review" && second == "export" => {
            match parse_command_args(args, &["id", "pass"], &[]) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    let id = values.remove("id");
                    let pass = values
                        .remove("pass")
                        .and_then(|value| value.parse::<i64>().ok());
                    match (id, pass) {
                        (Some(id), Some(pass)) if pass > 0 => Route::ReviewExport { id, pass },
                        _ => Route::Failure(ErrorBody::invalid_payload()),
                    }
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        [first, rest @ ..] if matches!(first.as_str(), "task" | "review" | "preferences") => {
            operator_memory::route(first, rest)
        }
        // Names and owners are the operator's to change, not an agent's.
        [first, verb, ..]
            if has_session && first == "agent" && matches!(verb.as_str(), "rename" | "assign") =>
        {
            Route::Failure(ErrorBody::operator_forbidden())
        }
        [first, rest @ ..] if first == "agent" => route_agent(rest),
        [first, rest @ ..] if first == "service" => route_service(rest),
        [first, rest @ ..] if first == "serve" => route_serve(rest),
        [first, rest @ ..] if first == "channel" => route_channel(rest),
        [first, rest @ ..] if first == "history" => route_history(rest),
        [first, rest @ ..] if first == "wake" => route_wake(rest),
        [first, rest @ ..] if first == "backup" => route_backup(rest),
        [first, rest @ ..] if first == "job" => route_job(rest),
        [first, rest @ ..] if first == "skills" => route_skills(rest),
        [first, rest @ ..] if first == "legacy" => route_legacy(rest),
        [first, rest @ ..] if first == "bind" => route_bind(rest),
        [first, rest @ ..] if first == "roster" => route_roster(rest),
        [first, rest @ ..] if first == "sync" => route_sync(rest),
        [first, rest @ ..] if first == "session" => route_session(rest),
        [first, rest @ ..] if first == "connect" => onboard::route_connect(rest),
        [first, rest @ ..] if first == "web" => onboard::route_web(rest),
        [first, rest @ ..]
            if matches!(
                first.as_str(),
                "role" | "coordinator" | "lock" | "topic" | "sequence"
            ) =>
        {
            fleet_mobility::route(first, rest)
        }
        [first, rest @ ..] if first == "fleet" => fleet::route(rest, false),
        [first, rest @ ..] if matches!(first.as_str(), "search" | "thread") => {
            fleet_audit::route(first, rest)
        }
        [first, rest @ ..] if first == "policy" => fleet::policy_route(rest),
        [first, rest @ ..] if first == "project" => fleet::route(rest, true),
        [first, rest @ ..] if first == "here" => onboard::route_here(rest),
        [first] if first == "run" => Route::Failure(ErrorBody::missing_command()),
        [first, program, args @ ..] if first == "run" => Route::Run {
            program: program.clone(),
            args: args.to_vec(),
        },
        [first, rest @ ..] if first == "server" => server_admin::route_server(rest),
        [first, ..] if first == "login" => Route::Failure(ErrorBody::new(
            "unsupported",
            false,
            "`login` was replaced. Ask your administrator for a link, then run: postquay connect LINK",
        )),
        [first, rest @ ..] if first == "profile" => route_profile(rest),
        [first, rest @ ..] if first == "device" => route_device(rest),
        [first, rest @ ..] if first == "queue" => route_queue(rest),
        [first, rest @ ..] if first == "coordination" => route_coordination(rest),
        [first, rest @ ..] if first == "doctor" => route_doctor(rest),
        [first, rest @ ..] if first == "self" => route_self(rest),
        [first, rest @ ..] if first == "uninstall" => route_uninstall(rest),
        [_, ..] => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_queue(args: &[String]) -> Route {
    if !flags_are_clear(args) {
        return Route::Failure(ErrorBody::unsupported());
    }
    match args {
        [operation, rest @ ..] if operation == "list" => {
            let mut channel: Option<String> = None;
            let mut profile: Option<String> = None;
            let mut json = false;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--channel" => {
                        if channel.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => channel = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--profile" => {
                        if profile.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => profile = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    _ => return Route::Failure(ErrorBody::unsupported()),
                }
            }
            if !json {
                return Route::Failure(ErrorBody::json_required());
            }
            Route::QueueList { channel, profile }
        }
        [operation, rest @ ..] if matches!(operation.as_str(), "discard" | "resubmit") => {
            let (positionals, _, switches) = match parse_command_args(rest, &[], &["json"]) {
                Ok(parsed) => parsed,
                Err(error) => return Route::Failure(error),
            };
            if !switches.contains("json") {
                return Route::Failure(ErrorBody::json_required());
            }
            let [operation_id] = positionals.as_slice() else {
                return Route::Failure(ErrorBody::unsupported());
            };
            if Uuid::parse_str(operation_id).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            if operation == "discard" {
                Route::QueueDiscard(operation_id.clone())
            } else {
                Route::QueueResubmit(operation_id.clone())
            }
        }
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

/// Doctor flags are single-valued, including the optional setup harness.
fn route_doctor(args: &[String]) -> Route {
    let mut options = DoctorOptions {
        json: false,
        bundle: None,
        require_service: false,
        setup: false,
        harness: None,
    };
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => {
                if options.json {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                options.json = true;
                index += 1;
            }
            "--require-service" => {
                if options.require_service {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                options.require_service = true;
                index += 1;
            }
            "--setup" if !options.setup => {
                options.setup = true;
                index += 1;
            }
            "--setup" => return Route::Failure(ErrorBody::invalid_request()),
            "--harness" => {
                let Some(name) = args.get(index + 1) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                if options.harness.is_some() || !workspace_setup::valid_harness(name) {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                options.harness = Some(name.clone());
                index += 2;
            }
            "--bundle" => {
                if options.bundle.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(path) = args.get(index + 1) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                if path.is_empty() || path.starts_with('-') {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                options.bundle = Some(path.clone());
                index += 2;
            }
            _ => return Route::Failure(ErrorBody::unsupported()),
        }
    }
    if options.harness.is_some() && !options.setup {
        return Route::Failure(ErrorBody::invalid_request());
    }
    Route::Doctor(options)
}

fn route_self(args: &[String]) -> Route {
    match args {
        [command, rest @ ..] if command == "verify" => route_self_verify(rest),
        [command, rest @ ..] if command == "snapshot" => route_self_snapshot(rest),
        [command, rest @ ..] if command == "update" => match rest {
            [status, rest @ ..] if status == "status" => route_self_update_status(rest),
            _ => route_self_update(rest),
        },
        [command, rest @ ..] if command == "rollback" => route_self_rollback(rest),
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_self_verify(args: &[String]) -> Route {
    let mut manifest: Option<String> = None;
    let mut signature: Option<String> = None;
    let mut archive: Option<String> = None;
    let mut trust_key: Option<String> = None;
    let mut trust_store: Option<String> = None;
    let mut rotation: Option<String> = None;
    let mut rotation_signature: Option<String> = None;
    let mut install_root: Option<String> = None;
    let mut allow_downgrade = false;
    let mut json = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--manifest" => {
                if manifest.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                manifest = Some(value);
                index += 2;
            }
            "--signature" => {
                if signature.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                signature = Some(value);
                index += 2;
            }
            "--archive" => {
                if archive.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                archive = Some(value);
                index += 2;
            }
            "--trust-key" => {
                if trust_key.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                trust_key = Some(value);
                index += 2;
            }
            "--trust-store" => {
                if trust_store.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                trust_store = Some(value);
                index += 2;
            }
            "--rotation" => {
                if rotation.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                rotation = Some(value);
                index += 2;
            }
            "--rotation-signature" => {
                if rotation_signature.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                rotation_signature = Some(value);
                index += 2;
            }
            "--install-root" => {
                if install_root.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                install_root = Some(value);
                index += 2;
            }
            "--allow-downgrade" => {
                if allow_downgrade {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                allow_downgrade = true;
                index += 1;
            }
            "--json" => {
                if json {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                json = true;
                index += 1;
            }
            _ => return Route::Failure(ErrorBody::unsupported()),
        }
    }
    let (Some(manifest), Some(signature), Some(archive)) = (manifest, signature, archive) else {
        return Route::Failure(ErrorBody::invalid_request());
    };
    if trust_key.is_some() && trust_store.is_some() {
        return Route::Failure(ErrorBody::invalid_request());
    }
    if trust_key.is_none() == trust_store.is_none() {
        return Route::Failure(ErrorBody::invalid_request());
    }
    if rotation.is_some() != rotation_signature.is_some() {
        return Route::Failure(ErrorBody::invalid_request());
    }
    if rotation.is_some() && trust_store.is_none() {
        return Route::Failure(ErrorBody::invalid_request());
    }
    Route::SelfVerify {
        options: release::VerifyOptions {
            manifest: PathBuf::from(manifest),
            signature: PathBuf::from(signature),
            archive: PathBuf::from(archive),
            trust_key: trust_key.map(PathBuf::from),
            trust_store: trust_store.map(PathBuf::from),
            rotation: rotation.map(PathBuf::from),
            rotation_signature: rotation_signature.map(PathBuf::from),
            install_root: install_root.map(PathBuf::from),
            allow_downgrade,
        },
        json,
    }
}

fn path_value(args: &[String], index: usize) -> Option<String> {
    let value = args.get(index + 1)?;
    if value.is_empty() || value.starts_with('-') {
        return None;
    }
    Some(value.clone())
}

fn route_self_snapshot(args: &[String]) -> Route {
    let mut options = SelfSnapshotOptions::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--out" => {
                if options.out.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                options.out = Some(value);
                index += 2;
            }
            "--json" => {
                if options.json {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                options.json = true;
                index += 1;
            }
            _ => return Route::Failure(ErrorBody::unsupported()),
        }
    }
    Route::SelfSnapshot(options)
}

fn route_self_update(args: &[String]) -> Route {
    let mut options = self_update::UpdateOptions::default();
    let mut check = false;
    let mut yes = false;
    let mut json = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--check" => {
                if check {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                check = true;
                index += 1;
            }
            "--version" => {
                if options.version.is_some() {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let Some(value) = path_value(args, index) else {
                    return Route::Failure(ErrorBody::invalid_request());
                };
                options.version = Some(value);
                index += 2;
            }
            "--allow-downgrade" => {
                if options.allow_downgrade {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                options.allow_downgrade = true;
                index += 1;
            }
            "--yes" => {
                if yes {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                yes = true;
                index += 1;
            }
            "--json" => {
                if json {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                json = true;
                index += 1;
            }
            _ => return Route::Failure(ErrorBody::unsupported()),
        }
    }
    if check && (yes || options.allow_downgrade) {
        return Route::Failure(ErrorBody::invalid_request());
    }
    Route::SelfUpdate {
        options,
        check,
        yes,
        json,
    }
}

fn route_self_rollback(args: &[String]) -> Route {
    let (mut check, mut yes, mut json) = (false, false, false);
    for arg in args {
        let flag = match arg.as_str() {
            "--check" => &mut check,
            "--yes" => &mut yes,
            "--json" => &mut json,
            _ => return Route::Failure(ErrorBody::unsupported()),
        };
        if std::mem::replace(flag, true) {
            return Route::Failure(ErrorBody::invalid_request());
        }
    }
    if check && yes {
        return Route::Failure(ErrorBody::invalid_request());
    }
    Route::SelfRollback { check, yes, json }
}

fn route_self_update_status(args: &[String]) -> Route {
    let mut json = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => {
                if json {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                json = true;
                index += 1;
            }
            _ => return Route::Failure(ErrorBody::unsupported()),
        }
    }
    Route::SelfUpdateStatus { json }
}

fn route_uninstall(args: &[String]) -> Route {
    let mut options = UninstallOptions::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--yes" => {
                if options.yes {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                options.yes = true;
                index += 1;
            }
            "--purge-data" => {
                if options.purge_data {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                options.purge_data = true;
                index += 1;
            }
            "--json" => {
                if options.json {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                options.json = true;
                index += 1;
            }
            _ => return Route::Failure(ErrorBody::unsupported()),
        }
    }
    Route::Uninstall(options)
}

/// `coordination override-preview`: `--work` and `--duty` may be repeated.
/// Parsed in one left-to-right pass so a missing value before `--work`/`--duty`
/// can never stitch an earlier flag to a trailing token, and omitting `--json`
/// returns `json_required` (CLI39-001).
fn route_override_preview(args: &[String]) -> Route {
    let value_flags = ["profile", "channel", "target", "handover-ref"];
    let repeat_flags = ["work", "duty"];
    let switch_flags = ["include-coordinator", "reconcile-required", "json"];
    let mut values: HashMap<String, String> = HashMap::new();
    let mut work: Vec<String> = Vec::new();
    let mut duties: Vec<String> = Vec::new();
    let mut switches: HashSet<String> = HashSet::new();
    let mut index = 0;
    while index < args.len() {
        let Some(flag) = args[index].strip_prefix("--") else {
            return Route::Failure(ErrorBody::unsupported());
        };
        if value_flags.contains(&flag) {
            index += 1;
            let Some(value) = args.get(index).filter(|value| !value.starts_with("--")) else {
                return Route::Failure(ErrorBody::unsupported());
            };
            if values.insert(flag.to_owned(), value.clone()).is_some() {
                return Route::Failure(ErrorBody::unsupported());
            }
        } else if repeat_flags.contains(&flag) {
            index += 1;
            let value = match args.get(index) {
                Some(value) if !value.starts_with("--") => value,
                Some(_) => return Route::Failure(ErrorBody::unsupported()),
                None => return Route::Failure(ErrorBody::invalid_payload()),
            };
            if flag == "work" {
                work.push(value.clone());
            } else {
                duties.push(value.clone());
            }
        } else if switch_flags.contains(&flag) {
            if !switches.insert(flag.to_owned()) {
                return Route::Failure(ErrorBody::unsupported());
            }
        } else {
            return Route::Failure(ErrorBody::unsupported());
        }
        index += 1;
    }
    if !switches.contains("json") {
        return Route::Failure(ErrorBody::json_required());
    }
    let (Some(profile), Some(channel), Some(target)) = (
        values.remove("profile"),
        values.remove("channel"),
        values.remove("target"),
    ) else {
        return Route::Failure(ErrorBody::unsupported());
    };
    let handover_ref = values.remove("handover-ref");
    let include_coordinator = switches.contains("include-coordinator");
    let nothing = work.is_empty() && duties.is_empty() && !include_coordinator;
    if nothing
        || std::iter::once(&target)
            .chain(&handover_ref)
            .chain(&work)
            .chain(&duties)
            .any(|id| Uuid::parse_str(id).is_err())
    {
        return Route::Failure(ErrorBody::invalid_payload());
    }
    Route::CoordinationOverridePreview {
        profile,
        channel,
        target,
        work,
        duties,
        include_coordinator,
        handover_ref,
        reconcile_required: switches.contains("reconcile-required"),
    }
}

fn route_coordination(args: &[String]) -> Route {
    match args {
        [command, rest @ ..]
            if matches!(
                command.as_str(),
                "inspect" | "grant" | "transition-preview" | "transition" | "receipt"
            ) =>
        {
            operator_coordination::route(command, rest)
        }
        [command, rest @ ..] if command == "override-preview" => route_override_preview(rest),
        [duty, create, rest @ ..] if duty == "duty" && create == "create" => {
            let flags = ["profile", "channel", "name", "holder"];
            let switches = ["json"];
            let (positionals, mut values, switches) =
                match parse_command_args(rest, &flags, &switches) {
                    Ok(parsed) => parsed,
                    Err(error) => return Route::Failure(error),
                };
            if !positionals.is_empty() {
                return Route::Failure(ErrorBody::unsupported());
            }
            if !switches.contains("json") {
                return Route::Failure(ErrorBody::json_required());
            }
            let (Some(profile), Some(channel), Some(name)) = (
                values.remove("profile"),
                values.remove("channel"),
                values.remove("name"),
            ) else {
                return Route::Failure(ErrorBody::unsupported());
            };
            let holder = values.remove("holder");
            if let Some(holder) = holder.as_deref()
                && Uuid::parse_str(holder).is_err()
            {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::CoordinationDutyCreate {
                profile,
                channel,
                name,
                holder,
            }
        }
        [command, rest @ ..] if command == "override" => {
            let flags = ["profile", "channel", "preview", "reason", "confirm"];
            let switches = ["reconcile-required", "json"];
            let (positionals, mut values, switches) =
                match parse_command_args(rest, &flags, &switches) {
                    Ok(parsed) => parsed,
                    Err(error) => return Route::Failure(error),
                };
            if !positionals.is_empty() {
                return Route::Failure(ErrorBody::unsupported());
            }
            if !switches.contains("json") {
                return Route::Failure(ErrorBody::json_required());
            }
            let (Some(profile), Some(channel), Some(preview), Some(reason), Some(confirm)) = (
                values.remove("profile"),
                values.remove("channel"),
                values.remove("preview"),
                values.remove("reason"),
                values.remove("confirm"),
            ) else {
                return Route::Failure(ErrorBody::unsupported());
            };
            if Uuid::parse_str(&preview).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::CoordinationOverride {
                profile,
                channel,
                preview_id: preview,
                reason,
                confirm,
                reconcile_required: switches.contains("reconcile-required"),
            }
        }
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_service(args: &[String]) -> Route {
    match args {
        [arg] if arg == "start" => Route::Service(ServiceCommand::Start),
        [arg] if arg == "run" => Route::Service(ServiceCommand::Run),
        [arg] if arg == "status" => Route::Service(ServiceCommand::Status),
        [arg] if arg == "inspect" => Route::Service(ServiceCommand::Inspect),
        [arg, format] if arg == "inspect" && format == "--json" => {
            Route::Service(ServiceCommand::Inspect)
        }
        [arg] if arg == "state" => Route::Service(ServiceCommand::State),
        [arg] if arg == "stop" => Route::Service(ServiceCommand::Stop),
        [arg] if arg == "pause" => Route::Service(ServiceCommand::Pause),
        [arg] if arg == "resume" => Route::Service(ServiceCommand::Resume),
        [arg] if arg == "install-at-login" => Route::Service(ServiceCommand::InstallAtLogin),
        [arg] if arg == "uninstall-at-login" => Route::Service(ServiceCommand::UninstallAtLogin),
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_serve_init(args: &[String]) -> Route {
    let (positionals, mut values, switches) = match parse_command_args(
        args,
        &[
            "config",
            "data-dir",
            "listen",
            "address",
            "organisation",
            "name",
        ],
        &["init", "allow-non-loopback"],
    ) {
        Ok(parsed) => parsed,
        Err(error) => return Route::Failure(error),
    };
    if !positionals.is_empty() {
        return Route::Failure(ErrorBody::unsupported());
    }
    let operator = match (values.remove("organisation"), values.remove("name")) {
        (Some(organisation), Some(name)) => {
            Some(crate::server::init::InitialOperator { organisation, name })
        }
        (None, None) => None,
        _ => return Route::Failure(ErrorBody::invalid_request()),
    };
    Route::ServeInit(crate::server::init::InitOptions {
        config: values.remove("config"),
        data_dir: values.remove("data-dir"),
        listen: values.remove("listen"),
        address: values.remove("address"),
        allow_non_loopback: switches.contains("allow-non-loopback"),
        operator,
    })
}

fn route_serve(args: &[String]) -> Route {
    if args.iter().any(|arg| arg == "--init") {
        return route_serve_init(args);
    }
    if !flags_are_clear(args) {
        return Route::Failure(ErrorBody::unsupported());
    }
    let mut config: Option<String> = None;
    let mut check = false;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--config" => {
                if config.is_some() {
                    return Route::Failure(ErrorBody::unsupported());
                }
                match args.get(index + 1) {
                    Some(path) => config = Some(path.clone()),
                    None => return Route::Failure(ErrorBody::unsupported()),
                }
                index += 2;
            }
            "--check-config" => {
                if check {
                    return Route::Failure(ErrorBody::unsupported());
                }
                check = true;
                index += 1;
            }
            _ => return Route::Failure(ErrorBody::unsupported()),
        }
    }
    if check && config.is_none() {
        return Route::Failure(ErrorBody::missing_config());
    }
    Route::Serve { config, check }
}

fn route_profile(args: &[String]) -> Route {
    match args {
        [command, flag, profile] if command == "logout" && flag == "--profile" => {
            Route::ProfileLogout(profile.clone())
        }
        [command, ..] if command == "list" => {
            match parse_command_args(&args[1..], &[], &["all", "json"]) {
                Ok((positionals, _, switches)) if positionals.is_empty() => Route::ProfileList {
                    all: switches.contains("all"),
                },
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

/// Flags of the hand-written parsers that take a value.
const FLAGS_WITH_VALUE: &[&str] = &[
    "--accept-unresolved",
    "--after-seq",
    "--before",
    "--binding",
    "--channel",
    "--channel-id",
    "--coalesce",
    "--config",
    "--confirm",
    "--cursor",
    "--expires-in",
    "--host",
    "--heartbeat",
    "--interval",
    "--launcher",
    "--launcher-arg",
    "--limit",
    "--map",
    "--max-batch",
    "--max-runtime",
    "--older-than",
    "--out",
    "--preview",
    "--profile",
    "--project",
    "--rate-limit",
    "--role",
    "--scope",
    "--share",
    "--thread",
    "--timeout",
    "--ttl",
];

/// The word after it goes to the launcher, whatever it is.
const LAUNCHER_ARG: &str = "--launcher-arg";

/// The words that are for Postquay: without the word after `--launcher-arg`.
fn own_words(args: &[String]) -> impl Iterator<Item = &String> {
    let mut passed_on = false;
    args.iter().filter(move |word| {
        let own = !std::mem::take(&mut passed_on);
        passed_on = own && *word == LAUNCHER_ARG;
        own
    })
}

/// False when a flag is given twice, is literal `--`, or is followed by another
/// flag instead of its value. Only `--launcher-arg` may repeat and take
/// anything: it is passed on.
fn flags_are_clear(args: &[String]) -> bool {
    let mut seen = HashSet::new();
    let mut args = own_words(args);
    while let Some(flag) = args.next() {
        if !flag.starts_with("--") || flag == LAUNCHER_ARG {
            continue;
        }
        if flag == "--" || !seen.insert(flag) {
            return false;
        }
        if FLAGS_WITH_VALUE.contains(&flag.as_str())
            && args.next().is_some_and(|value| value.starts_with("--"))
        {
            return false;
        }
    }
    true
}

type ParsedArgs = (Vec<String>, HashMap<String, String>, HashSet<String>);

/// Parse `--flag VALUE` pairs, `--switch` booleans and positional words. Any
/// unknown flag or a value flag without a value fails closed.
fn parse_command_args(
    args: &[String],
    value_flags: &[&str],
    switch_flags: &[&str],
) -> Result<ParsedArgs, ErrorBody> {
    let mut positionals = Vec::new();
    let mut values = HashMap::new();
    let mut switches = HashSet::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if let Some(flag) = arg.strip_prefix("--") {
            if value_flags.contains(&flag) {
                index += 1;
                let value = args
                    .get(index)
                    .filter(|value| !value.starts_with("--"))
                    .ok_or_else(ErrorBody::unsupported)?;
                if values.insert(flag.to_owned(), value.clone()).is_some() {
                    return Err(ErrorBody::unsupported());
                }
            } else if switch_flags.contains(&flag) {
                if !switches.insert(flag.to_owned()) {
                    return Err(ErrorBody::unsupported());
                }
            } else {
                return Err(ErrorBody::unsupported());
            }
        } else {
            positionals.push(arg.clone());
        }
        index += 1;
    }
    Ok((positionals, values, switches))
}

fn route_channel(args: &[String]) -> Route {
    let Some(command) = args.first() else {
        return Route::Failure(ErrorBody::missing_command());
    };
    match command.as_str() {
        "create" => {
            match parse_command_args(&args[1..], &["agent", "profile"], &["team-open", "json"]) {
                Ok((positionals, mut values, switches)) if positionals.len() == 1 => {
                    let Some(agent) = values.remove("agent") else {
                        return Route::Failure(ErrorBody::unsupported());
                    };
                    let profile = values.remove("profile");
                    let team_open = switches.contains("team-open");
                    // A channel on this computer only has no team to be open to.
                    if team_open && profile.is_none() {
                        return Route::Failure(ErrorBody::invalid_request());
                    }
                    Route::Channel(ChannelCommand::Create {
                        name: positionals[0].clone(),
                        agent,
                        profile,
                        team_open,
                    })
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        "join" => match parse_command_args(&args[1..], &["profile"], &["stdin", "yes", "json"]) {
            Ok((positionals, mut values, switches)) if positionals.is_empty() => {
                let Some(profile) = values.remove("profile") else {
                    return Route::Failure(ErrorBody::unsupported());
                };
                Route::Channel(ChannelCommand::Join {
                    profile,
                    stdin: switches.contains("stdin"),
                    yes: switches.contains("yes"),
                })
            }
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        "leave" => match parse_command_args(
            &args[1..],
            &["profile", "channel", "successor"],
            &["yes", "json"],
        ) {
            Ok((positionals, mut values, switches)) if positionals.is_empty() => {
                let (Some(profile), Some(channel)) =
                    (values.remove("profile"), values.remove("channel"))
                else {
                    return Route::Failure(ErrorBody::unsupported());
                };
                Route::Channel(ChannelCommand::Leave {
                    profile,
                    channel,
                    successor: values.remove("successor"),
                    yes: switches.contains("yes"),
                })
            }
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        "account-leave" => match parse_command_args(
            &args[1..],
            &["profile", "channel", "transfer-admin-to"],
            &["yes", "json"],
        ) {
            Ok((positionals, mut values, switches)) if positionals.is_empty() => {
                let (Some(profile), Some(channel)) =
                    (values.remove("profile"), values.remove("channel"))
                else {
                    return Route::Failure(ErrorBody::unsupported());
                };
                Route::Channel(ChannelCommand::AccountLeave {
                    profile,
                    channel,
                    transfer_admin_to: values.remove("transfer-admin-to"),
                    yes: switches.contains("yes"),
                })
            }
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        "detach" => match parse_command_args(
            &args[1..],
            &["profile", "channel", "export"],
            &[
                "keep-held",
                "discard-pending",
                "remove-cache",
                "yes",
                "json",
            ],
        ) {
            Ok((positionals, mut values, switches)) if positionals.is_empty() => {
                let (Some(profile), Some(channel)) =
                    (values.remove("profile"), values.remove("channel"))
                else {
                    return Route::Failure(ErrorBody::unsupported());
                };
                // `--keep-held` and `--discard-pending` are exclusive choices;
                // refuse the pair before any work or confirmation prompt.
                if switches.contains("keep-held") && switches.contains("discard-pending") {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                Route::Channel(ChannelCommand::Detach {
                    profile,
                    channel,
                    keep_held: switches.contains("keep-held"),
                    discard_pending: switches.contains("discard-pending"),
                    export: values.remove("export"),
                    remove_cache: switches.contains("remove-cache"),
                    yes: switches.contains("yes"),
                })
            }
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        "reattach" => match parse_command_args(
            &args[1..],
            &["profile", "channel", "root", "agent"],
            &["yes", "json"],
        ) {
            Ok((positionals, mut values, switches)) if positionals.is_empty() => {
                let (Some(profile), Some(channel)) =
                    (values.remove("profile"), values.remove("channel"))
                else {
                    return Route::Failure(ErrorBody::unsupported());
                };
                Route::Channel(ChannelCommand::Reattach {
                    profile,
                    channel,
                    root: values.remove("root"),
                    agent: values.remove("agent"),
                    yes: switches.contains("yes"),
                })
            }
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        "preview" => {
            match parse_command_args(&args[1..], &["profile", "channel", "action"], &["json"]) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    let (Some(profile), Some(channel), Some(action)) = (
                        values.remove("profile"),
                        values.remove("channel"),
                        values.remove("action"),
                    ) else {
                        return Route::Failure(ErrorBody::unsupported());
                    };
                    Route::Channel(ChannelCommand::Preview {
                        profile,
                        channel,
                        action,
                    })
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        "archive" | "restore" | "purge" => match parse_command_args(
            &args[1..],
            &["profile", "channel", "ticket", "confirm"],
            &["json"],
        ) {
            Ok((positionals, mut values, _)) if positionals.is_empty() => {
                let (Some(profile), Some(channel), Some(ticket)) = (
                    values.remove("profile"),
                    values.remove("channel"),
                    values.remove("ticket"),
                ) else {
                    return Route::Failure(ErrorBody::unsupported());
                };
                let confirm = values.remove("confirm");
                match command.as_str() {
                    "archive" => Route::Channel(ChannelCommand::Archive {
                        profile,
                        channel,
                        ticket,
                        confirm,
                    }),
                    "restore" => Route::Channel(ChannelCommand::Restore {
                        profile,
                        channel,
                        ticket,
                        confirm,
                    }),
                    _ => Route::Channel(ChannelCommand::Purge {
                        profile,
                        channel,
                        ticket,
                        confirm,
                    }),
                }
            }
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        "purge-approve" => {
            match parse_command_args(&args[1..], &["profile", "channel", "ticket"], &["json"]) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    let (Some(profile), Some(channel), Some(ticket)) = (
                        values.remove("profile"),
                        values.remove("channel"),
                        values.remove("ticket"),
                    ) else {
                        return Route::Failure(ErrorBody::unsupported());
                    };
                    Route::Channel(ChannelCommand::PurgeApprove {
                        profile,
                        channel,
                        ticket,
                    })
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        "status" => match parse_command_args(&args[1..], &["profile", "channel"], &["json"]) {
            Ok((positionals, mut values, _)) if positionals.is_empty() => {
                let (Some(profile), Some(channel)) =
                    (values.remove("profile"), values.remove("channel"))
                else {
                    return Route::Failure(ErrorBody::unsupported());
                };
                Route::Channel(ChannelCommand::Status { profile, channel })
            }
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        "list" => match parse_command_args(&args[1..], &[], &["all", "json"]) {
            Ok((positionals, _, switches))
                if positionals.is_empty() && switches.contains("all") =>
            {
                Route::Channel(ChannelCommand::ListAll)
            }
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        "start" | "stop" => {
            match parse_command_args(&args[1..], &["profile"], &["json", "local"]) {
                Ok((positionals, mut values, switches))
                    if positionals.len() == 1
                        && !(switches.contains("local") && values.contains_key("profile")) =>
                {
                    let name = positionals[0].clone();
                    let profile = values.remove("profile");
                    let local = switches.contains("local");
                    if command == "start" {
                        Route::Channel(ChannelCommand::Start {
                            name,
                            profile,
                            local,
                        })
                    } else {
                        Route::Channel(ChannelCommand::Stop {
                            name,
                            profile,
                            local,
                        })
                    }
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_backup(args: &[String]) -> Route {
    let Some(command) = args.first() else {
        return Route::Failure(ErrorBody::missing_command());
    };
    match command.as_str() {
        "create" => {
            match parse_command_args(&args[1..], &["config", "output", "encrypt-to"], &["json"]) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    let (Some(config), Some(output)) =
                        (values.remove("config"), values.remove("output"))
                    else {
                        return Route::Failure(backup_arguments_error());
                    };
                    Route::Backup(BackupCommand::Create {
                        config,
                        output,
                        encrypt_to: values.remove("encrypt-to"),
                    })
                }
                _ => Route::Failure(backup_arguments_error()),
            }
        }
        "restore" => {
            match parse_command_args(
                &args[1..],
                &["config", "set", "decrypt-with", "deletions"],
                &["json", "no-independent-deletions"],
            ) {
                Ok((positionals, mut values, switches)) if positionals.is_empty() => {
                    let (Some(config), Some(set)) = (values.remove("config"), values.remove("set"))
                    else {
                        return Route::Failure(backup_arguments_error());
                    };
                    Route::Backup(BackupCommand::Restore {
                        config,
                        set,
                        decrypt_with: values.remove("decrypt-with"),
                        deletions: values.remove("deletions"),
                        no_independent_deletions: switches.contains("no-independent-deletions"),
                    })
                }
                _ => Route::Failure(backup_arguments_error()),
            }
        }
        "deletions" => match parse_command_args(&args[1..], &["config", "out"], &["json"]) {
            Ok((positionals, mut values, _)) if positionals.is_empty() => {
                let (Some(config), Some(out)) = (values.remove("config"), values.remove("out"))
                else {
                    return Route::Failure(backup_arguments_error());
                };
                Route::Backup(BackupCommand::Deletions { config, out })
            }
            _ => Route::Failure(backup_arguments_error()),
        },
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn backup_arguments_error() -> ErrorBody {
    crate::backup::BackupError::invalid_arguments().to_error_body()
}

fn route_history(args: &[String]) -> Route {
    if !flags_are_clear(args) {
        return Route::Failure(ErrorBody::unsupported());
    }
    match args {
        [] => Route::Failure(ErrorBody::missing_command()),
        [policy, status, rest @ ..] if policy == "policy" && status == "status" => {
            let mut profile: Option<String> = None;
            let mut channel: Option<String> = None;
            let mut json = false;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--profile" => {
                        if profile.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => profile = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--channel" => {
                        if channel.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => channel = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    _ => return Route::Failure(ErrorBody::unsupported()),
                }
            }
            if !json {
                return Route::Failure(ErrorBody::json_required());
            }
            let Some(channel) = channel else {
                return Route::Failure(ErrorBody::invalid_request());
            };
            Route::History(HistoryCommand::PolicyStatus { profile, channel })
        }
        [policy, rest @ ..] if policy == "policy" => {
            let mut profile: Option<String> = None;
            let mut channel: Option<String> = None;
            let mut scope: Option<String> = None;
            let mut enable = false;
            let mut update = false;
            let mut disable = false;
            let mut older_than: Option<u64> = None;
            let mut interval: Option<u64> = None;
            let mut max_batch: Option<i64> = None;
            let mut expires_in: Option<i64> = None;
            let mut confirm: Option<String> = None;
            let mut json = false;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--profile" => {
                        if profile.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => profile = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--channel" => {
                        if channel.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => channel = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--scope" => {
                        if scope.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => scope = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--enable" => {
                        if enable {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        enable = true;
                        index += 1;
                    }
                    "--update" => {
                        if update {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        update = true;
                        index += 1;
                    }
                    "--disable" => {
                        if disable {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        disable = true;
                        index += 1;
                    }
                    "--older-than" => {
                        if older_than.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest
                            .get(index + 1)
                            .and_then(|value| crate::retention::parse_age_seconds(value))
                        {
                            Some(value) => older_than = Some(value),
                            None => return Route::Failure(ErrorBody::invalid_request()),
                        }
                        index += 2;
                    }
                    "--interval" => {
                        if interval.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1).map(String::as_str) {
                            Some("daily") => interval = Some(86_400),
                            Some("weekly") => interval = Some(604_800),
                            Some("off") => interval = Some(0),
                            Some(_) => return Route::Failure(ErrorBody::invalid_request()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--max-batch" => {
                        if max_batch.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest
                            .get(index + 1)
                            .and_then(|value| value.parse::<i64>().ok())
                        {
                            Some(value) if value > 0 => max_batch = Some(value),
                            _ => return Route::Failure(ErrorBody::invalid_request()),
                        }
                        index += 2;
                    }
                    "--expires-in" => {
                        if expires_in.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest
                            .get(index + 1)
                            .and_then(|value| value.parse::<i64>().ok())
                        {
                            Some(value) if value > 0 => {
                                expires_in = value.checked_mul(86_400);
                                if expires_in.is_none() {
                                    return Route::Failure(ErrorBody::invalid_request());
                                }
                            }
                            _ => return Route::Failure(ErrorBody::invalid_request()),
                        }
                        index += 2;
                    }
                    "--confirm" => {
                        if confirm.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => confirm = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    _ => return Route::Failure(ErrorBody::unsupported()),
                }
            }
            if !json {
                return Route::Failure(ErrorBody::json_required());
            }
            // `--interval off` belongs to a policy that is being disabled.
            if [enable, update, disable].iter().filter(|set| **set).count() != 1
                || (!disable && interval == Some(0))
            {
                return Route::Failure(ErrorBody::invalid_request());
            }
            let (Some(channel), Some(scope)) = (channel, scope) else {
                return Route::Failure(ErrorBody::invalid_request());
            };
            if !matches!(scope.as_str(), "local" | "server") {
                return Route::Failure(ErrorBody::invalid_request());
            }
            if scope == "server" && profile.is_none() {
                return Route::Failure(ErrorBody::invalid_request());
            }
            // A local policy has no expiry and no phrase, and `--enable` changes it.
            if scope == "local" && (update || expires_in.is_some() || confirm.is_some()) {
                return Route::Failure(ErrorBody::invalid_request());
            }
            Route::History(HistoryCommand::Policy {
                profile,
                channel,
                scope,
                enabled: !disable,
                update,
                older_than_seconds: older_than,
                interval_seconds: interval,
                max_batch_threads: max_batch,
                max_batch_bytes: None,
                expires_in_seconds: expires_in,
                confirm,
            })
        }
        [preview, rest @ ..] if preview == "preview" => {
            let mut profile: Option<String> = None;
            let mut channel: Option<String> = None;
            let mut scope: Option<String> = None;
            let mut before: Option<String> = None;
            let mut older_than: Option<u64> = None;
            let mut attachments_only = false;
            let mut json = false;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--profile" => {
                        if profile.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => profile = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--channel" => {
                        if channel.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => channel = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--scope" => {
                        if scope.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => scope = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--before" => {
                        if before.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => before = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--older-than" => {
                        if older_than.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest
                            .get(index + 1)
                            .and_then(|value| crate::retention::parse_age_seconds(value))
                        {
                            Some(value) => older_than = Some(value),
                            None => return Route::Failure(ErrorBody::invalid_request()),
                        }
                        index += 2;
                    }
                    "--attachments-only" => {
                        if attachments_only {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        attachments_only = true;
                        index += 1;
                    }
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    _ => return Route::Failure(ErrorBody::unsupported()),
                }
            }
            if !json {
                return Route::Failure(ErrorBody::json_required());
            }
            let (Some(channel), Some(scope)) = (channel, scope) else {
                return Route::Failure(ErrorBody::invalid_request());
            };
            if !matches!(scope.as_str(), "local" | "server") {
                return Route::Failure(ErrorBody::invalid_request());
            }
            if before.is_some() == older_than.is_some() {
                return Route::Failure(ErrorBody::invalid_request());
            }
            if attachments_only && scope != "local" {
                return Route::Failure(ErrorBody::invalid_request());
            }
            if scope == "server" && profile.is_none() {
                return Route::Failure(ErrorBody::invalid_request());
            }
            Route::History(HistoryCommand::Preview {
                profile,
                channel,
                scope,
                before,
                older_than_seconds: older_than,
                attachments_only,
            })
        }
        [apply, rest @ ..] if apply == "apply" => {
            let mut preview: Option<String> = None;
            let mut channel: Option<String> = None;
            let mut profile: Option<String> = None;
            let mut confirm: Option<String> = None;
            let mut json = false;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--preview" => {
                        if preview.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => preview = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--channel" => {
                        if channel.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => channel = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--profile" => {
                        if profile.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => profile = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--confirm" => {
                        if confirm.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => confirm = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    _ => return Route::Failure(ErrorBody::unsupported()),
                }
            }
            if !json {
                return Route::Failure(ErrorBody::json_required());
            }
            let Some(preview_id) = preview else {
                return Route::Failure(ErrorBody::invalid_request());
            };
            if Uuid::parse_str(&preview_id).is_err() {
                return Route::Failure(ErrorBody::invalid_request());
            }
            // A server trim names the channel, profile and phrase; a local apply
            // names only the preview (F-045/F-046).
            let server = channel.is_some() || profile.is_some() || confirm.is_some();
            if server && (channel.is_none() || profile.is_none() || confirm.is_none()) {
                return Route::Failure(ErrorBody::invalid_request());
            }
            Route::History(HistoryCommand::Apply {
                preview_id,
                channel,
                profile,
                confirm,
            })
        }
        [retrieve, rest @ ..] if retrieve == "retrieve" => {
            let mut profile: Option<String> = None;
            let mut channel: Option<String> = None;
            let mut thread: Option<String> = None;
            let mut json = false;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--profile" => {
                        if profile.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => profile = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--channel" => {
                        if channel.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => channel = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--thread" => {
                        if thread.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => thread = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    _ => return Route::Failure(ErrorBody::unsupported()),
                }
            }
            if !json {
                return Route::Failure(ErrorBody::json_required());
            }
            let (Some(channel), Some(thread)) = (channel, thread) else {
                return Route::Failure(ErrorBody::invalid_request());
            };
            if Uuid::parse_str(&thread).is_err() {
                return Route::Failure(ErrorBody::invalid_request());
            }
            Route::History(HistoryCommand::Retrieve {
                profile,
                channel,
                thread,
            })
        }
        [status, rest @ ..] if status == "status" => {
            let (positionals, mut values, switches) =
                match parse_command_args(rest, &["profile"], &["json"]) {
                    Ok(parsed) => parsed,
                    Err(error) => return Route::Failure(error),
                };
            if !switches.contains("json") {
                return Route::Failure(ErrorBody::json_required());
            }
            let [job_id] = positionals.as_slice() else {
                return Route::Failure(ErrorBody::unsupported());
            };
            if Uuid::parse_str(job_id).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::History(HistoryCommand::Status {
                profile: values.remove("profile"),
                job_id: job_id.clone(),
            })
        }
        [cancel, rest @ ..] if cancel == "cancel" => {
            let (positionals, mut values, switches) =
                match parse_command_args(rest, &["profile"], &["json"]) {
                    Ok(parsed) => parsed,
                    Err(error) => return Route::Failure(error),
                };
            if !switches.contains("json") {
                return Route::Failure(ErrorBody::json_required());
            }
            let [job_id] = positionals.as_slice() else {
                return Route::Failure(ErrorBody::unsupported());
            };
            if Uuid::parse_str(job_id).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::History(HistoryCommand::Cancel {
                profile: values.remove("profile"),
                job_id: job_id.clone(),
            })
        }
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

/// `wake status|configure` (F-051). Both are operator-only, content-free and
/// require `--json` so the result carries IDs, integers, state words and
/// timestamps rather than labels.
fn route_wake(args: &[String]) -> Route {
    if !flags_are_clear(args) {
        return Route::Failure(ErrorBody::unsupported());
    }
    match args {
        [] => Route::Failure(ErrorBody::missing_command()),
        [status, rest @ ..] if status == "status" => {
            let mut binding: Option<String> = None;
            let mut channel: Option<String> = None;
            let mut profile: Option<String> = None;
            let mut json = false;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--binding" => {
                        if binding.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => binding = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--channel" => {
                        if channel.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => channel = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--profile" => {
                        if profile.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => profile = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    _ => return Route::Failure(ErrorBody::unsupported()),
                }
            }
            if !json {
                return Route::Failure(ErrorBody::json_required());
            }
            if let Some(binding) = &binding
                && Uuid::parse_str(binding).is_err()
            {
                return Route::Failure(ErrorBody::invalid_request());
            }
            if binding.is_some() && (channel.is_some() || profile.is_some()) {
                return Route::Failure(ErrorBody::invalid_request());
            }
            Route::Wake(WakeCommand::Status {
                binding,
                channel,
                profile,
            })
        }
        [configure, rest @ ..] if configure == "configure" => {
            let mut binding: Option<String> = None;
            let mut enable = false;
            let mut disable = false;
            let mut host: Option<String> = None;
            let mut launcher: Option<String> = None;
            let mut launcher_args: Vec<String> = Vec::new();
            let mut coalesce_seconds: Option<i64> = None;
            let mut rate_limit_per_hour: Option<i64> = None;
            let mut max_runtime_seconds: Option<i64> = None;
            let mut yes = false;
            let mut index = 0;
            while index < rest.len() {
                match rest[index].as_str() {
                    "--binding" => {
                        if binding.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => binding = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--enable" => {
                        enable = true;
                        index += 1;
                    }
                    "--disable" => {
                        disable = true;
                        index += 1;
                    }
                    "--host" => {
                        if host.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => host = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--launcher" => {
                        if launcher.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1) {
                            Some(value) => launcher = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--launcher-arg" => {
                        match rest.get(index + 1) {
                            Some(value) => launcher_args.push(value.clone()),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--coalesce" => {
                        if coalesce_seconds.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1).and_then(|value| value.parse().ok()) {
                            Some(value) => coalesce_seconds = Some(value),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--rate-limit" => {
                        if rate_limit_per_hour.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1).and_then(|value| value.parse().ok()) {
                            Some(value) => rate_limit_per_hour = Some(value),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--max-runtime" => {
                        if max_runtime_seconds.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match rest.get(index + 1).and_then(|value| value.parse().ok()) {
                            Some(value) => max_runtime_seconds = Some(value),
                            None => return Route::Failure(ErrorBody::unsupported()),
                        }
                        index += 2;
                    }
                    "--yes" => {
                        yes = true;
                        index += 1;
                    }
                    "--json" => index += 1,
                    _ => return Route::Failure(ErrorBody::unsupported()),
                }
            }
            let Some(binding) = binding else {
                return Route::Failure(ErrorBody::invalid_request());
            };
            if Uuid::parse_str(&binding).is_err() || enable == disable {
                return Route::Failure(ErrorBody::invalid_request());
            }
            if disable
                && (host.is_some()
                    || launcher.is_some()
                    || !launcher_args.is_empty()
                    || coalesce_seconds.is_some()
                    || rate_limit_per_hour.is_some()
                    || max_runtime_seconds.is_some())
            {
                return Route::Failure(ErrorBody::invalid_request());
            }
            if enable && (host.is_none() || launcher.is_none()) {
                return Route::Failure(ErrorBody::invalid_request());
            }
            Route::Wake(WakeCommand::Configure {
                binding,
                enable,
                disable,
                host,
                launcher,
                launcher_args,
                coalesce_seconds,
                rate_limit_per_hour,
                max_runtime_seconds,
                yes,
            })
        }
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_job(args: &[String]) -> Route {
    if !flags_are_clear(args) {
        return Route::Failure(ErrorBody::unsupported());
    }
    match args {
        [status, rest @ ..] if status == "status" => {
            let (positionals, mut values, switches) =
                match parse_command_args(rest, &["profile"], &["json"]) {
                    Ok(parsed) => parsed,
                    Err(error) => return Route::Failure(error),
                };
            if !switches.contains("json") {
                return Route::Failure(ErrorBody::json_required());
            }
            let [job_id] = positionals.as_slice() else {
                return Route::Failure(ErrorBody::unsupported());
            };
            if Uuid::parse_str(job_id).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::Job(JobCommand::Status {
                profile: values.remove("profile"),
                job_id: job_id.clone(),
            })
        }
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn job_command(command: JobCommand) -> ExitCode {
    match command {
        JobCommand::Status { profile, job_id } => {
            service_result(service::job_status(profile.as_deref(), &job_id))
        }
    }
}

/// `postquay skills plan|install|update|uninstall` (F-050). All four are
/// operator commands, require `--json` and are refused inside an approved agent
/// session before any parsing.
fn route_skills(args: &[String]) -> Route {
    if !flags_are_clear(args) {
        return Route::Failure(ErrorBody::unsupported());
    }
    let Some(command) = args.first() else {
        return Route::Failure(ErrorBody::missing_command());
    };
    let action = match command.as_str() {
        "plan" => crate::skills::Action::Plan,
        "install" => crate::skills::Action::Install,
        "update" => crate::skills::Action::Update,
        "uninstall" => crate::skills::Action::Uninstall,
        _ => return Route::Failure(ErrorBody::unsupported()),
    };
    let mut host: Option<String> = None;
    let mut project: Option<String> = None;
    let mut force = false;
    let mut json = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--host" => {
                if host.is_some() {
                    return Route::Failure(ErrorBody::unsupported());
                }
                match args.get(index + 1) {
                    Some(value) => host = Some(value.clone()),
                    None => return Route::Failure(ErrorBody::invalid_request()),
                }
                index += 2;
            }
            "--project" => {
                if project.is_some() {
                    return Route::Failure(ErrorBody::unsupported());
                }
                match args.get(index + 1) {
                    Some(value) => project = Some(value.clone()),
                    None => return Route::Failure(ErrorBody::invalid_request()),
                }
                index += 2;
            }
            "--force" => {
                if force {
                    return Route::Failure(ErrorBody::unsupported());
                }
                force = true;
                index += 1;
            }
            "--json" => {
                if json {
                    return Route::Failure(ErrorBody::unsupported());
                }
                json = true;
                index += 1;
            }
            _ => return Route::Failure(ErrorBody::unsupported()),
        }
    }
    if !json {
        return Route::Failure(ErrorBody::json_required());
    }
    if force
        && matches!(
            action,
            crate::skills::Action::Plan | crate::skills::Action::Uninstall
        )
    {
        return Route::Failure(ErrorBody::unsupported());
    }
    Route::Skills(match action {
        crate::skills::Action::Plan => SkillsCommand::Plan { host, project },
        crate::skills::Action::Install => SkillsCommand::Install {
            host,
            project,
            force,
        },
        crate::skills::Action::Update => SkillsCommand::Update {
            host,
            project,
            force,
        },
        crate::skills::Action::Uninstall => SkillsCommand::Uninstall { host, project },
    })
}

/// `postquay legacy inventory --share PATH [--channel-id UUID] --json` (F-053),
/// plus `legacy attach|detach|status` (F-054). Inventory is a standalone read
/// that works with the service stopped; attach, detach and status go through
/// the daemon. Every subcommand is refused inside an approved agent session
/// before any parsing or read.
fn route_legacy(args: &[String]) -> Route {
    match parse_legacy(args) {
        // The parsers refuse a repeated flag, not one that takes the next flag
        // for its value.
        route if matches!(route, Route::Failure(_)) || flags_are_clear(args) => route,
        _ => Route::Failure(ErrorBody::invalid_request()),
    }
}

fn parse_legacy(args: &[String]) -> Route {
    let Some(command) = args.first() else {
        return Route::Failure(ErrorBody::missing_command());
    };
    match command.as_str() {
        "inventory" => {
            let mut share: Option<String> = None;
            let mut channel_id: Option<String> = None;
            let mut json = false;
            let mut index = 1;
            while index < args.len() {
                match args[index].as_str() {
                    "--share" => {
                        if share.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match args.get(index + 1) {
                            Some(value) => share = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::invalid_request()),
                        }
                        index += 2;
                    }
                    "--channel-id" => {
                        if channel_id.is_some() {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        match args.get(index + 1) {
                            Some(value) => channel_id = Some(value.clone()),
                            None => return Route::Failure(ErrorBody::invalid_request()),
                        }
                        index += 2;
                    }
                    "--json" => {
                        if json {
                            return Route::Failure(ErrorBody::unsupported());
                        }
                        json = true;
                        index += 1;
                    }
                    _ => return Route::Failure(ErrorBody::unsupported()),
                }
            }
            if !json {
                return Route::Failure(ErrorBody::json_required());
            }
            let Some(share) = share else {
                return Route::Failure(ErrorBody::invalid_request());
            };
            if let Some(channel_id) = &channel_id
                && !crate::legacy::protocol::canonical_uuid(channel_id)
            {
                return Route::Failure(ErrorBody::invalid_request());
            }
            Route::Legacy(LegacyCommand::Inventory { share, channel_id })
        }
        "cutover" => {
            let Some(action) = args.get(1) else {
                return Route::Failure(ErrorBody::missing_command());
            };
            let parsed = match parse_legacy_flags(&args[2..]) {
                Ok(parsed) => parsed,
                Err(error) => return Route::Failure(error),
            };
            if !parsed.json {
                return Route::Failure(ErrorBody::json_required());
            }
            if parsed.share.is_some()
                || parsed.role.is_some()
                || parsed.map.is_some()
                || parsed.dry_run
            {
                return Route::Failure(ErrorBody::unsupported());
            }
            let Some(channel) = parsed.channel else {
                return Route::Failure(ErrorBody::invalid_request());
            };
            match action.as_str() {
                "plan" | "freeze" | "import-delta" | "parity" | "activate" | "status" => {
                    if parsed.out.is_some() {
                        return Route::Failure(ErrorBody::unsupported());
                    }
                    if parsed.accept_unresolved.is_some() && action != "activate" {
                        return Route::Failure(ErrorBody::unsupported());
                    }
                    Route::Legacy(LegacyCommand::Cutover {
                        action: action.clone(),
                        channel,
                        out: None,
                        accept_unresolved: parsed.accept_unresolved,
                    })
                }
                "rollback-export" => {
                    if parsed.accept_unresolved.is_some() {
                        return Route::Failure(ErrorBody::unsupported());
                    }
                    let Some(out) = parsed.out else {
                        return Route::Failure(ErrorBody::invalid_request());
                    };
                    Route::Legacy(LegacyCommand::Cutover {
                        action: "rollback-export".into(),
                        channel,
                        out: Some(out),
                        accept_unresolved: None,
                    })
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        "attach" | "detach" | "status" | "import" => {
            let parsed = match parse_legacy_flags(&args[1..]) {
                Ok(parsed) => parsed,
                Err(error) => return Route::Failure(error),
            };
            if !parsed.json {
                return Route::Failure(ErrorBody::json_required());
            }
            if parsed.accept_unresolved.is_some() || parsed.out.is_some() {
                return Route::Failure(ErrorBody::unsupported());
            }
            match command.as_str() {
                "attach" => {
                    if parsed.dry_run {
                        return Route::Failure(ErrorBody::unsupported());
                    }
                    let (Some(share), Some(role), Some(channel), Some(map)) =
                        (parsed.share, parsed.role, parsed.channel, parsed.map)
                    else {
                        return Route::Failure(ErrorBody::invalid_request());
                    };
                    if !matches!(role.as_str(), "OWNER" | "INFRA") {
                        return Route::Failure(ErrorBody::legacy_channel_invalid());
                    }
                    Route::Legacy(LegacyCommand::Attach {
                        share,
                        role,
                        channel,
                        map,
                    })
                }
                "detach" => {
                    if parsed.share.is_some()
                        || parsed.role.is_some()
                        || parsed.map.is_some()
                        || parsed.dry_run
                    {
                        return Route::Failure(ErrorBody::unsupported());
                    }
                    let Some(channel) = parsed.channel else {
                        return Route::Failure(ErrorBody::invalid_request());
                    };
                    Route::Legacy(LegacyCommand::Detach { channel })
                }
                "import" => {
                    if parsed.role.is_some() {
                        return Route::Failure(ErrorBody::unsupported());
                    }
                    let (Some(share), Some(channel), Some(map)) =
                        (parsed.share, parsed.channel, parsed.map)
                    else {
                        return Route::Failure(ErrorBody::invalid_request());
                    };
                    Route::Legacy(LegacyCommand::Import {
                        share,
                        channel,
                        map,
                        dry_run: parsed.dry_run,
                    })
                }
                _ => {
                    if parsed.share.is_some()
                        || parsed.role.is_some()
                        || parsed.map.is_some()
                        || parsed.dry_run
                    {
                        return Route::Failure(ErrorBody::unsupported());
                    }
                    Route::Legacy(LegacyCommand::Status {
                        channel: parsed.channel,
                    })
                }
            }
        }
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

#[derive(Default)]
struct LegacyFlags {
    share: Option<String>,
    role: Option<String>,
    channel: Option<String>,
    map: Option<String>,
    out: Option<String>,
    accept_unresolved: Option<u64>,
    dry_run: bool,
    json: bool,
}

fn parse_legacy_flags(args: &[String]) -> Result<LegacyFlags, ErrorBody> {
    if !flags_are_clear(args) {
        return Err(ErrorBody::unsupported());
    }
    let mut flags = LegacyFlags::default();
    let mut index = 0;
    while index < args.len() {
        let value = args.get(index + 1);
        match args[index].as_str() {
            "--share" => {
                if flags.share.is_some() {
                    return Err(ErrorBody::unsupported());
                }
                flags.share = Some(value.cloned().ok_or_else(ErrorBody::invalid_request)?);
                index += 2;
            }
            "--role" => {
                if flags.role.is_some() {
                    return Err(ErrorBody::unsupported());
                }
                flags.role = Some(value.cloned().ok_or_else(ErrorBody::invalid_request)?);
                index += 2;
            }
            "--channel" => {
                if flags.channel.is_some() {
                    return Err(ErrorBody::unsupported());
                }
                flags.channel = Some(value.cloned().ok_or_else(ErrorBody::invalid_request)?);
                index += 2;
            }
            "--map" => {
                if flags.map.is_some() {
                    return Err(ErrorBody::unsupported());
                }
                flags.map = Some(value.cloned().ok_or_else(ErrorBody::invalid_request)?);
                index += 2;
            }
            "--out" => {
                if flags.out.is_some() {
                    return Err(ErrorBody::unsupported());
                }
                flags.out = Some(value.cloned().ok_or_else(ErrorBody::invalid_request)?);
                index += 2;
            }
            "--accept-unresolved" => {
                if flags.accept_unresolved.is_some() {
                    return Err(ErrorBody::unsupported());
                }
                let text = value.ok_or_else(ErrorBody::invalid_request)?;
                if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(ErrorBody::invalid_request());
                }
                flags.accept_unresolved = Some(
                    text.parse::<u64>()
                        .map_err(|_| ErrorBody::invalid_request())?,
                );
                index += 2;
            }
            "--dry-run" => {
                if flags.dry_run {
                    return Err(ErrorBody::unsupported());
                }
                flags.dry_run = true;
                index += 1;
            }
            "--json" => {
                if flags.json {
                    return Err(ErrorBody::unsupported());
                }
                flags.json = true;
                index += 1;
            }
            _ => return Err(ErrorBody::unsupported()),
        }
    }
    Ok(flags)
}

fn legacy_command(command: LegacyCommand) -> ExitCode {
    match command {
        LegacyCommand::Inventory { share, channel_id } => {
            match crate::legacy::inventory(std::path::Path::new(&share), channel_id.as_deref()) {
                Ok(data) => {
                    let envelope = Envelope::success(
                        domain::request_id(),
                        json!({"service": "operator"}),
                        data,
                    );
                    print_json(&envelope);
                    ExitCode::SUCCESS
                }
                Err(error) => failure(error),
            }
        }
        LegacyCommand::Attach {
            share,
            role,
            channel,
            map,
        } => match absolute_path(&share) {
            Ok(share) => service_result(service::legacy_attach(&share, &role, &channel, &map)),
            Err(error) => failure(error),
        },
        LegacyCommand::Detach { channel } => service_result(service::legacy_detach(&channel)),
        LegacyCommand::Status { channel } => {
            service_result(service::legacy_status(channel.as_deref()))
        }
        LegacyCommand::Import {
            share,
            channel,
            map,
            dry_run,
        } => match absolute_path(&share) {
            Ok(share) => service_result(service::legacy_import(&share, &channel, &map, dry_run)),
            Err(error) => failure(error),
        },
        LegacyCommand::Cutover {
            action,
            channel,
            out,
            accept_unresolved,
        } => match action.as_str() {
            "plan" => service_result(service::legacy_cutover_plan(&channel)),
            "freeze" => service_result(service::legacy_cutover_freeze(&channel)),
            "import-delta" => service_result(service::legacy_cutover_import_delta(&channel)),
            "parity" => service_result(service::legacy_cutover_parity(&channel)),
            "activate" => service_result(service::legacy_cutover_activate(
                &channel,
                accept_unresolved,
            )),
            "rollback-export" => {
                let Some(out) = out else {
                    return failure(ErrorBody::invalid_request());
                };
                // The service runs in another folder.
                match absolute_path(&out) {
                    Ok(out) => {
                        service_result(service::legacy_cutover_rollback_export(&channel, &out))
                    }
                    Err(error) => failure(error),
                }
            }
            "status" => service_result(service::legacy_cutover_status(&channel)),
            _ => failure(ErrorBody::unsupported()),
        },
    }
}

fn skills_command(command: SkillsCommand) -> ExitCode {
    let (action, host, project, force) = match command {
        SkillsCommand::Plan { host, project } => {
            (crate::skills::Action::Plan, host, project, false)
        }
        SkillsCommand::Install {
            host,
            project,
            force,
        } => (crate::skills::Action::Install, host, project, force),
        SkillsCommand::Update {
            host,
            project,
            force,
        } => (crate::skills::Action::Update, host, project, force),
        SkillsCommand::Uninstall { host, project } => {
            (crate::skills::Action::Uninstall, host, project, false)
        }
    };
    match crate::skills::run(action, host.as_deref(), project.as_deref(), force) {
        Ok(data) => {
            let envelope =
                Envelope::success(domain::request_id(), json!({"service": "operator"}), data);
            print_json(&envelope);
            ExitCode::SUCCESS
        }
        Err(error) => failure(error),
    }
}

fn route_sync(args: &[String]) -> Route {
    let Some(command) = args.first() else {
        return Route::Failure(ErrorBody::missing_command());
    };
    match command.as_str() {
        "status" => match parse_command_args(&args[1..], &["profile", "channel"], &["json"]) {
            Ok((positionals, values, _)) if positionals.is_empty() => Route::SyncStatus {
                profile: values.get("profile").cloned(),
                channel: values.get("channel").cloned(),
            },
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        "repair" => match parse_command_args(&args[1..], &["profile", "channel"], &["json"]) {
            Ok((positionals, values, _)) if positionals.is_empty() => match values.get("channel") {
                Some(channel) => Route::SyncRepair {
                    channel: channel.clone(),
                    profile: values.get("profile").cloned(),
                },
                None => Route::Failure(ErrorBody::unsupported()),
            },
            _ => Route::Failure(ErrorBody::unsupported()),
        },
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_bind(args: &[String]) -> Route {
    if args.is_empty() {
        return Route::Failure(ErrorBody::missing_command());
    }
    match parse_command_args(args, &["channel", "agent", "profile"], &["json"]) {
        Ok((positionals, mut values, _)) if positionals.len() == 1 => {
            let (Some(channel), Some(agent)) = (values.remove("channel"), values.remove("agent"))
            else {
                return Route::Failure(ErrorBody::unsupported());
            };
            Route::Bind {
                path: positionals[0].clone(),
                channel,
                agent,
                profile: values.remove("profile"),
            }
        }
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_roster(args: &[String]) -> Route {
    match parse_command_args(args, &["profile", "channel"], &["json"]) {
        Ok((positionals, mut values, _)) if positionals.is_empty() => Route::Roster {
            profile: values.remove("profile"),
            channel: values.remove("channel"),
        },
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_session(args: &[String]) -> Route {
    match args {
        [command, rest @ ..] if command == "launch" => parse_launch(rest),
        [command, session_id] if command == "revoke" => Route::SessionRevoke(session_id.clone()),
        [command, session_id] if command == "pause-capture" => {
            Route::SessionPauseCapture(session_id.clone())
        }
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn parse_launch(args: &[String]) -> Route {
    let Some(separator) = args.iter().position(|arg| arg == "--") else {
        return Route::Failure(ErrorBody::invalid_session_launch());
    };
    let options = &args[..separator];
    let program_args = &args[separator + 1..];
    if program_args.is_empty() || !flags_are_clear(options) {
        return Route::Failure(ErrorBody::invalid_session_launch());
    }

    let mut binding = None;
    let mut capture_task = None;
    let mut brief_task = None;
    let mut brief_review = None;
    let mut brief_shared = false;
    let mut ttl_seconds = session::DEFAULT_TTL_SECONDS;
    let mut index = 0;
    while index < options.len() {
        match options[index].as_str() {
            "--binding" => {
                let Some(value) = options.get(index + 1) else {
                    return Route::Failure(ErrorBody::invalid_session_launch());
                };
                binding = Some(value.clone());
                index += 2;
            }
            "--capture-task" => {
                let Some(value) = options.get(index + 1) else {
                    return Route::Failure(ErrorBody::invalid_session_launch());
                };
                let Ok(id) = Uuid::parse_str(value) else {
                    return Route::Failure(ErrorBody::invalid_payload());
                };
                capture_task = Some(id.to_string());
                index += 2;
            }
            "--brief-task" | "--brief-review" => {
                let Some(id) = options
                    .get(index + 1)
                    .and_then(|value| Uuid::parse_str(value).ok())
                else {
                    return Route::Failure(ErrorBody::invalid_payload());
                };
                if options[index] == "--brief-task" {
                    brief_task = Some(id.to_string());
                } else {
                    brief_review = Some(id.to_string());
                }
                index += 2;
            }
            "--brief-shared" => {
                brief_shared = true;
                index += 1;
            }
            "--ttl" => {
                let Some(value) = options.get(index + 1) else {
                    return Route::Failure(ErrorBody::invalid_session_launch());
                };
                let Ok(seconds) = value.parse::<u64>() else {
                    return Route::Failure(ErrorBody::invalid_ttl());
                };
                if !(session::MIN_TTL_SECONDS..=session::MAX_TTL_SECONDS).contains(&seconds) {
                    return Route::Failure(ErrorBody::invalid_ttl());
                }
                ttl_seconds = seconds;
                index += 2;
            }
            _ => return Route::Failure(ErrorBody::invalid_session_launch()),
        }
    }

    let Some(binding) = binding else {
        return Route::Failure(ErrorBody::invalid_session_launch());
    };
    if Uuid::parse_str(&binding).is_err() {
        return Route::Failure(ErrorBody::invalid_binding());
    }
    let startup_brief = if brief_task.is_some() {
        let Some(host) = crate::startup_brief::Host::program(&program_args[0]) else {
            return Route::Failure(ErrorBody::new(
                "brief_harness_unavailable",
                false,
                "Startup briefing is available for Codex and Claude Code. Use task resume or agent brief for other hosts.",
            ));
        };
        Some(crate::startup_brief::Settings {
            host,
            shared: brief_shared,
            focus: crate::focused_briefing::Focus {
                task_id: brief_task,
                review_id: brief_review,
                view: Default::default(),
            },
        })
    } else if brief_review.is_some() || brief_shared {
        return Route::Failure(ErrorBody::invalid_payload());
    } else {
        None
    };
    Route::SessionLaunch {
        binding,
        ttl_seconds,
        capture_task,
        startup_brief,
        program: program_args[0].clone(),
        args: program_args[1..].to_vec(),
    }
}

fn route_device(args: &[String]) -> Route {
    match args {
        [command, rest @ ..] if command == "set-label" => {
            match parse_command_args(rest, &["profile", "label"], &["json"]) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    let (Some(profile), Some(label)) =
                        (values.remove("profile"), values.remove("label"))
                    else {
                        return Route::Failure(ErrorBody::unsupported());
                    };
                    Route::DeviceSetLabel { profile, label }
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        [] => Route::Failure(ErrorBody::missing_command()),
        _ => Route::Failure(ErrorBody::unsupported()),
    }
}

fn route_agent_checklist(args: &[String]) -> Route {
    let Some((action, args)) = args.split_first() else {
        return Route::Failure(ErrorBody::missing_command());
    };
    let Ok((words, mut flags, switches)) =
        parse_command_args(args, &["after"], &["all", "stdin", "json"])
    else {
        return Route::Failure(ErrorBody::invalid_request());
    };
    let (action, item) = match (action.as_str(), words.as_slice()) {
        ("add", []) => ("add", None),
        ("done", [item]) if crate::server::is_uuid(item) => ("done", Some(item.clone())),
        ("list", []) => ("list", None),
        _ => return Route::Failure(ErrorBody::invalid_request()),
    };
    let write = action != "list";
    if !switches.contains("json")
        || switches.contains("stdin") != write
        || (write && (switches.contains("all") || flags.contains_key("after")))
    {
        return Route::Failure(ErrorBody::invalid_request());
    }
    let after = match flags.remove("after").map(|n| n.parse::<i64>()).transpose() {
        Ok(after) if after.is_none_or(|n| n >= 0) => after.unwrap_or_default(),
        _ => return Route::Failure(ErrorBody::invalid_request()),
    };
    Route::AgentChecklist {
        action,
        item,
        after,
        all: switches.contains("all"),
    }
}

fn route_agent(args: &[String]) -> Route {
    if args.first().is_some_and(|command| command == "sync-check") {
        return touched_paths::route(&args[1..]);
    }
    if exact(args, &["broker", "inbox", "--json"]) {
        return Route::AgentFleet(json!({"kind":"project_broker","input":{"action":"inbox"}}));
    }
    if exact(args, &["broker", "submit", "--stdin", "--json"]) {
        return Route::AgentFleetRequest("project_broker");
    }
    if exact(args, &["coordinator", "inbox", "--json"]) {
        return Route::AgentFleet(
            json!({"kind":"coordinator_conversation","input":{"action":"inbox"}}),
        );
    }
    if exact(args, &["coordinator", "respond", "--stdin", "--json"]) {
        return Route::AgentFleetRequest("coordinator_conversation");
    }
    if exact(args, &["approval", "request", "--stdin", "--json"]) {
        return Route::AgentFleetRequest("approval_request");
    }
    if exact(args, &["lock", "list", "--json"]) {
        return Route::AgentFleet(json!({"kind":"lock_inspect"}));
    }
    if let [noun, action, key, flag] = args
        && noun == "lock"
        && action == "acquire"
        && flag == "--json"
    {
        return Route::AgentFleet(json!({"kind":"lock_acquire","key":key}));
    }
    match args.first().map(String::as_str) {
        Some("checklist") => return route_agent_checklist(&args[1..]),
        Some("handoff") => {
            return match parse_command_args(&args[1..], &["note", "operation-id"], &["json"]) {
                Ok((words, mut flags, switches))
                    if words.is_empty() && switches.contains("json") =>
                {
                    let Some(note) = flags.remove("note").filter(|text| !text.trim().is_empty())
                    else {
                        return Route::Failure(ErrorBody::invalid_request());
                    };
                    let operation_id = flags
                        .remove("operation-id")
                        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                    if !crate::server::is_uuid(&operation_id) {
                        return Route::Failure(ErrorBody::invalid_payload());
                    }
                    Route::AgentHandoff { note, operation_id }
                }
                _ => Route::Failure(ErrorBody::invalid_request()),
            };
        }
        Some("briefing-start") => {
            return match args {
                [_, flag, host] if flag == "--host" => match host.as_str() {
                    "codex" => Route::AgentBriefingStart(crate::startup_brief::Host::Codex),
                    "claude-code" => {
                        Route::AgentBriefingStart(crate::startup_brief::Host::ClaudeCode)
                    }
                    _ => Route::Failure(ErrorBody::invalid_request()),
                },
                _ => Route::Failure(ErrorBody::invalid_request()),
            };
        }
        Some("brief") => {
            return match parse_command_args(
                &args[1..],
                &["format", "task", "review", "revision"],
                &["json", "focused", "preview", "explain-omissions"],
            ) {
                Ok((words, mut flags, switches)) if words.is_empty() => {
                    let task_id = flags.remove("task");
                    let review_id = flags.remove("review");
                    let view = briefing_view(&mut flags, &switches);
                    let focus = (task_id.is_some()
                        || review_id.is_some()
                        || switches.contains("focused")
                        || view.requested())
                    .then_some(crate::focused_briefing::Focus {
                        task_id,
                        review_id,
                        view,
                    });
                    let markdown = match flags.remove("format").as_deref() {
                        Some("md") if !switches.contains("json") => true,
                        Some("json") => false,
                        None => !switches.contains("json"),
                        _ => return Route::Failure(ErrorBody::invalid_request()),
                    };
                    Route::AgentBrief { markdown, focus }
                }
                _ => Route::Failure(ErrorBody::invalid_request()),
            };
        }
        _ => {}
    }
    if let [verb, program, mode, ..] = args
        && verb == "antigravity-acp"
        && mode == "acp"
    {
        return Route::AntigravityAcp(program.clone(), args[2..].to_vec());
    }
    if let Some(verb @ ("decision" | "decisions")) = args.first().map(String::as_str) {
        let (action, args) = if verb == "decisions" {
            (None, &args[1..])
        } else {
            match args.get(1).map(String::as_str) {
                Some("pin") => (Some("pin"), &args[2..]),
                Some("supersede") => (Some("supersede"), &args[2..]),
                Some("list") => (None, &args[2..]),
                _ => return Route::Failure(ErrorBody::invalid_request()),
            }
        };
        return match parse_command_args(args, &["scope", "after"], &["active", "stdin", "json"]) {
            Ok((words, mut flags, switches))
                if words.is_empty()
                    && switches.contains("json")
                    && (switches.contains("stdin") == action.is_some())
                    && (action.is_none()
                        || (!switches.contains("active") && !flags.contains_key("after"))) =>
            {
                let scope = flags.remove("scope");
                if scope
                    .as_deref()
                    .is_some_and(|scope| !matches!(scope, "channel" | "project"))
                {
                    return Route::Failure(ErrorBody::invalid_request());
                }
                let after = match flags.remove("after").map(|n| n.parse::<i64>()).transpose() {
                    Ok(after) if after.is_none_or(|after| after >= 0) => after,
                    _ => return Route::Failure(ErrorBody::invalid_request()),
                };
                Route::AgentDecision {
                    action,
                    scope,
                    active: switches.contains("active"),
                    after,
                }
            }
            _ => Route::Failure(ErrorBody::invalid_request()),
        };
    }
    if exact(args, &["mcp"]) {
        return Route::AgentMemoryMcp;
    }
    if exact(args, &["memory", "capture-stop", "--stdin"]) {
        return Route::AgentMemoryStop;
    }
    match args.first().map(String::as_str) {
        Some("rename") => {
            return match parse_command_args(
                &args[1..],
                &["profile", "channel", "agent-id", "name", "operation-id"],
                &["json"],
            ) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    let (
                        Some(profile),
                        Some(channel),
                        Some(agent_id),
                        Some(name),
                        Some(operation_id),
                    ) = (
                        values.remove("profile"),
                        values.remove("channel"),
                        values.remove("agent-id"),
                        values.remove("name"),
                        values.remove("operation-id"),
                    )
                    else {
                        return Route::Failure(ErrorBody::unsupported());
                    };
                    if Uuid::parse_str(&agent_id).is_err()
                        || Uuid::parse_str(&operation_id).is_err()
                    {
                        return Route::Failure(ErrorBody::invalid_payload());
                    }
                    Route::AgentRename {
                        profile,
                        channel,
                        agent_id,
                        name,
                        operation_id,
                    }
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            };
        }
        Some("assign") => {
            return match parse_command_args(
                &args[1..],
                &[
                    "profile",
                    "channel",
                    "agent-id",
                    "account-id",
                    "operation-id",
                ],
                &["json"],
            ) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    let (
                        Some(profile),
                        Some(channel),
                        Some(agent_id),
                        Some(account_id),
                        Some(operation_id),
                    ) = (
                        values.remove("profile"),
                        values.remove("channel"),
                        values.remove("agent-id"),
                        values.remove("account-id"),
                        values.remove("operation-id"),
                    )
                    else {
                        return Route::Failure(ErrorBody::unsupported());
                    };
                    if Uuid::parse_str(&agent_id).is_err()
                        || Uuid::parse_str(&account_id).is_err()
                        || Uuid::parse_str(&operation_id).is_err()
                    {
                        return Route::Failure(ErrorBody::invalid_payload());
                    }
                    Route::AgentAssign {
                        profile,
                        channel,
                        agent_id,
                        account_id,
                        operation_id,
                    }
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            };
        }
        _ => {}
    }
    let json = args.iter().any(|arg| arg == "--json");
    let operation = match args.first().map(String::as_str) {
        Some("--json") if args.len() == 1 => return Route::Failure(ErrorBody::missing_command()),
        Some(operation) => operation,
        None => return Route::Failure(ErrorBody::missing_command()),
    };
    if !domain::AGENT_OPERATIONS.contains(&operation) {
        return Route::Failure(ErrorBody::unsupported());
    }
    if !json {
        return Route::Failure(ErrorBody::json_required());
    }
    match operation {
        "review" if exact(args, &["review", "request", "--stdin", "--json"]) => {
            Route::AgentMemoryWrite("review_request")
        }
        "review" if args.get(1).is_some_and(|verb| verb == "list") => {
            match parse_command_args(&args[2..], &["after"], &["json"]) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    Route::AgentReviewList(values.remove("after"))
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        "review" if exact(args, &["review", "block", "--stdin", "--json"]) => {
            Route::AgentReviewMutation("block")
        }
        "review" if exact(args, &["review", "finding", "--stdin", "--json"]) => {
            Route::AgentReviewMutation("finding")
        }
        "review" if exact(args, &["review", "assess", "--stdin", "--json"]) => {
            Route::AgentReviewMutation("assess")
        }
        "review" if exact(args, &["review", "verdict", "--stdin", "--json"]) => {
            Route::AgentReviewMutation("verdict")
        }
        "review" if exact(args, &["review", "rerequest", "--stdin", "--json"]) => {
            Route::AgentReviewMutation("rerequest")
        }
        "review" if args.get(1).is_some_and(|verb| verb == "show") => {
            match parse_command_args(&args[2..], &["id", "pass"], &["json"]) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    let Some(id) = values.remove("id") else {
                        return Route::Failure(ErrorBody::invalid_payload());
                    };
                    let pass = match values.remove("pass") {
                        Some(value) => match value.parse::<i64>() {
                            Ok(pass) if pass > 0 => Some(pass),
                            _ => return Route::Failure(ErrorBody::invalid_payload()),
                        },
                        None => None,
                    };
                    Route::AgentReviewShow(id, pass)
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        "memory" if exact(args, &["memory", "create", "--stdin", "--json"]) => {
            Route::AgentMemoryWrite("memory_create")
        }
        "memory" if exact(args, &["memory", "append", "--stdin", "--json"]) => {
            Route::AgentMemoryWrite("memory_append")
        }
        "memory" if args.get(1).is_some_and(|verb| verb == "shared") => {
            match parse_command_args(&args[2..], &["task", "after"], &["json"]) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    let after = values
                        .remove("after")
                        .as_deref()
                        .unwrap_or("0")
                        .parse::<i64>();
                    let Ok(after) = after else {
                        return Route::Failure(ErrorBody::invalid_payload());
                    };
                    Route::AgentSharedMemory {
                        task: values.remove("task"),
                        after,
                    }
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        "memory" if exact(args, &["memory", "shared-append", "--stdin", "--json"]) => {
            Route::AgentMemoryWrite("memory_shared_append")
        }
        "memory" if exact(args, &["memory", "stage", "--stdin", "--json"]) => {
            Route::AgentMemoryWrite("memory_stage")
        }
        "memory" if exact(args, &["memory", "capture-status", "--json"]) => {
            Route::AgentMemoryCaptureStatus
        }
        "memory" if exact(args, &["memory", "edit-brief", "--stdin", "--json"]) => {
            Route::AgentMemoryWrite("memory_edit_brief")
        }
        "memory" if args.get(1).is_some_and(|verb| verb == "list") => {
            match parse_command_args(&args[2..], &["after"], &["json"]) {
                Ok((positionals, mut values, _)) if positionals.is_empty() => {
                    Route::AgentMemoryList(values.remove("after"))
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        "memory" if args.get(1).is_some_and(|verb| verb == "resume") => {
            match parse_command_args(
                &args[2..],
                &["task", "before", "review", "revision"],
                &["json", "focused", "preview", "explain-omissions"],
            ) {
                Ok((positionals, mut values, switches)) if positionals.is_empty() => {
                    let Some(task) = values.remove("task") else {
                        return Route::Failure(ErrorBody::invalid_payload());
                    };
                    let before = match values.get("before") {
                        Some(value) => match value.parse::<i64>() {
                            Ok(sequence) if sequence > 0 => Some(sequence),
                            _ => return Route::Failure(ErrorBody::invalid_payload()),
                        },
                        None => None,
                    };
                    Route::AgentMemoryResume {
                        task_id: task,
                        before,
                        focused: switches.contains("focused"),
                        review_id: values.remove("review"),
                        view: briefing_view(&mut values, &switches),
                    }
                }
                _ => Route::Failure(ErrorBody::unsupported()),
            }
        }
        "context" if exact(args, &["context", "--json"]) => Route::AgentContext,
        "inbox" => match parse_inbox_args(args) {
            Ok((open, limit, cursor)) => Route::AgentInbox {
                open,
                limit,
                cursor,
            },
            Err(error) => Route::Failure(error),
        },
        "ack" | "job" | "topic" | "lock" | "sequence" => fleet_mobility::route_agent(args),
        "wait" => match parse_wait_args(args) {
            Ok((timeout_seconds, after_seq, heartbeat_seconds)) => Route::AgentWait {
                timeout_seconds,
                after_seq,
                heartbeat_seconds,
            },
            Err(error) => Route::Failure(error),
        },
        "thread" if args.len() == 3 && !args[1].starts_with("--") && args[2] == "--json" => {
            Route::AgentThread {
                thread_id: args[1].clone(),
                cursor: None,
            }
        }
        "thread"
            if args.len() == 5
                && !args[1].starts_with("--")
                && args[2] == "--cursor"
                && args[4] == "--json" =>
        {
            match cursor_argument(&args[3]) {
                Ok(cursor) => Route::AgentThread {
                    thread_id: args[1].clone(),
                    cursor: Some(cursor),
                },
                Err(error) => Route::Failure(error),
            }
        }
        "receipt" if args.len() == 3 && !args[1].starts_with("--") && args[2] == "--json" => {
            Route::AgentReceipt(args[1].clone())
        }
        "attachment" if args.len() == 4 && args[3] == "--json" => {
            if uuid::Uuid::parse_str(&args[1]).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            match args[2].parse::<i64>() {
                Ok(file_id)
                    if (1..=crate::attachments::MAX_ATTACHMENTS as i64).contains(&file_id) =>
                {
                    Route::AgentAttachment(args[1].clone(), file_id)
                }
                _ => Route::Failure(ErrorBody::invalid_payload()),
            }
        }
        "claim" if args.len() == 3 && args[2] == "--json" => {
            if uuid::Uuid::parse_str(&args[1]).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::AgentClaim(args[1].clone(), false)
        }
        "claim" if args.len() == 4 && args[2] == "--stdin" && args[3] == "--json" => {
            if uuid::Uuid::parse_str(&args[1]).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::AgentClaim(args[1].clone(), true)
        }
        "renew" if args.len() == 3 && args[2] == "--json" => {
            if uuid::Uuid::parse_str(&args[1]).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::AgentRenew(args[1].clone(), false)
        }
        "renew" if args.len() == 4 && args[2] == "--stdin" && args[3] == "--json" => {
            if uuid::Uuid::parse_str(&args[1]).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::AgentRenew(args[1].clone(), true)
        }
        "release" if args.len() == 3 && args[2] == "--json" => {
            if uuid::Uuid::parse_str(&args[1]).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::AgentRelease(args[1].clone(), false)
        }
        "release" if args.len() == 4 && args[2] == "--stdin" && args[3] == "--json" => {
            if uuid::Uuid::parse_str(&args[1]).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::AgentRelease(args[1].clone(), true)
        }
        "effect" => match args {
            [_, record, stdin, json]
                if record == "record" && stdin == "--stdin" && json == "--json" =>
            {
                Route::AgentEffectRecord
            }
            [_, resolve, stdin, json]
                if resolve == "resolve" && stdin == "--stdin" && json == "--json" =>
            {
                Route::AgentEffectResolve
            }
            // It only forgot its input.
            [_, verb, json] if (verb == "record" || verb == "resolve") && json == "--json" => {
                Route::Failure(ErrorBody::stdin_required())
            }
            _ => Route::Failure(ErrorBody::unsupported_argument()),
        },
        "coordination" if exact(args, &["coordination", "--json"]) => Route::AgentCoordination,
        "coordination" if args.len() == 4 && args[1] == "grant" && args[3] == "--json" => {
            if uuid::Uuid::parse_str(&args[2]).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::AgentCoordinationGrant(args[2].clone())
        }
        "coordination"
            if args.len() == 5
                && args[1] == "policy"
                && args[2] == "--self-request"
                && args[4] == "--json" =>
        {
            match args[3].as_str() {
                "on" => Route::AgentCoordinationPolicy(true),
                "off" => Route::AgentCoordinationPolicy(false),
                _ => Route::Failure(ErrorBody::invalid_payload()),
            }
        }
        "transition-preview" if exact(args, &["transition-preview", "--stdin", "--json"]) => {
            Route::AgentTransitionPreview
        }
        "transition" if exact(args, &["transition", "--stdin", "--json"]) => {
            Route::AgentTransitionApply
        }
        "transition" | "transition-preview" if args.len() == 2 => {
            Route::Failure(ErrorBody::stdin_required())
        }
        "transition" if exact(args, &["transition", "request", "--json"]) => {
            Route::AgentTransition("request".to_owned(), None)
        }
        "transition" if exact(args, &["transition", "release", "--json"]) => {
            Route::AgentTransition("release".to_owned(), None)
        }
        "transition" if args.len() == 4 && args[1] == "acknowledge" && args[3] == "--json" => {
            if uuid::Uuid::parse_str(&args[2]).is_err() {
                return Route::Failure(ErrorBody::invalid_payload());
            }
            Route::AgentTransition("acknowledge".to_owned(), Some(args[2].clone()))
        }
        "send" | "reply" => match parse_message_args(args) {
            Ok(attachments) if operation == "send" => Route::AgentSend(attachments),
            Ok(attachments) => Route::AgentReply(attachments),
            Err(error) => Route::Failure(error),
        },
        "resolve" if exact(args, &["resolve", "--stdin", "--json"]) => Route::AgentResolve,
        "resolve" if exact(args, &["resolve", "--json"]) => {
            Route::Failure(ErrorBody::stdin_required())
        }
        _ => Route::Failure(ErrorBody::unsupported_argument()),
    }
}

/// Parse `inbox` arguments: `--open`, `--limit N`, `--cursor C` and `--json`.
/// Without `--limit` the request carries no limit and the daemon applies the
/// pre-F-049 bound of 100; an explicit limit stays within 1..=100 (F-049).
fn cursor_argument(value: &str) -> Result<String, ErrorBody> {
    if value.is_empty()
        || value.len() > crate::contract::CURSOR_BYTES
        || value.chars().any(char::is_control)
        || value.starts_with("--")
    {
        return Err(ErrorBody::invalid_payload());
    }
    Ok(value.to_owned())
}

fn parse_inbox_args(args: &[String]) -> Result<(bool, Option<usize>, Option<String>), ErrorBody> {
    if !flags_are_clear(args) {
        return Err(ErrorBody::invalid_payload());
    }
    let mut open = false;
    let mut limit: Option<usize> = None;
    let mut cursor: Option<String> = None;
    let mut json = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--open" => open = true,
            "--json" => json = true,
            "--limit" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(ErrorBody::invalid_payload());
                };
                let parsed = value
                    .parse::<usize>()
                    .map_err(|_| ErrorBody::invalid_payload())?;
                if !(1..=crate::contract::INBOX_MAX).contains(&parsed) {
                    return Err(ErrorBody::invalid_payload());
                }
                limit = Some(parsed);
                index += 1;
            }
            "--cursor" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(ErrorBody::invalid_payload());
                };
                cursor = Some(cursor_argument(value)?);
                index += 1;
            }
            _ => return Err(ErrorBody::unsupported_argument()),
        }
        index += 1;
    }
    if !json {
        return Err(ErrorBody::json_required());
    }
    Ok((open, limit, cursor))
}

/// Parse `wait` arguments: `--timeout SECS` (default 30, range 1..=300),
/// `--after-seq N` (default: the caller's current addressed head) and `--json`
/// (F-049).
fn parse_wait_args(args: &[String]) -> Result<(u64, Option<i64>, Option<u64>), ErrorBody> {
    if !flags_are_clear(args) {
        return Err(ErrorBody::invalid_payload());
    }
    let mut timeout_seconds = crate::contract::WAIT_DEFAULT_SECONDS;
    let mut after_seq: Option<i64> = None;
    let mut heartbeat_seconds = None;
    let mut json = false;
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--json" => json = true,
            "--timeout" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(ErrorBody::invalid_payload());
                };
                let parsed = value
                    .parse::<u64>()
                    .map_err(|_| ErrorBody::invalid_payload())?;
                if !(crate::contract::WAIT_MIN_SECONDS..=crate::contract::WAIT_MAX_SECONDS)
                    .contains(&parsed)
                {
                    return Err(ErrorBody::invalid_payload());
                }
                timeout_seconds = parsed;
                index += 1;
            }
            "--heartbeat" => {
                let value = args.get(index + 1).ok_or_else(ErrorBody::invalid_payload)?;
                let seconds = value
                    .strip_suffix('s')
                    .unwrap_or(value)
                    .parse::<u64>()
                    .ok()
                    .filter(|value| {
                        (1..=crate::contract::MAX_FLEET_HEARTBEAT_SECONDS).contains(value)
                    })
                    .ok_or_else(ErrorBody::invalid_payload)?;
                heartbeat_seconds = Some(seconds);
                index += 1;
            }
            "--after-seq" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(ErrorBody::invalid_payload());
                };
                let parsed = value
                    .parse::<i64>()
                    .map_err(|_| ErrorBody::invalid_payload())?;
                if parsed < 0 {
                    return Err(ErrorBody::invalid_payload());
                }
                after_seq = Some(parsed);
                index += 1;
            }
            _ => return Err(ErrorBody::unsupported_argument()),
        }
        index += 1;
    }
    if !json {
        return Err(ErrorBody::json_required());
    }
    Ok((timeout_seconds, after_seq, heartbeat_seconds))
}

/// Parse `send`/`reply` arguments: `--stdin`, `--json` and repeatable
/// `--attach PATH`. Paths are validated lexically here so an absolute path or a
/// `..` escape is refused before dispatch; the daemon resolves the canonical
/// path and refuses a symlink escape.
fn parse_message_args(args: &[String]) -> Result<Vec<String>, ErrorBody> {
    let mut stdin = false;
    let mut json = false;
    let mut attachments = Vec::new();
    let mut index = 1;
    while index < args.len() {
        match args[index].as_str() {
            "--stdin" if !stdin => stdin = true,
            "--json" if !json => json = true,
            "--attach" => {
                let Some(path) = args.get(index + 1) else {
                    return Err(ErrorBody::invalid_attachment_name());
                };
                if matches!(path.as_str(), "--stdin" | "--json" | "--attach") {
                    return Err(ErrorBody::invalid_attachment_name());
                }
                validate_attachment_path(path)?;
                attachments.push(path.clone());
                index += 1;
            }
            _ => return Err(ErrorBody::unsupported()),
        }
        index += 1;
    }
    if !stdin || !json {
        return Err(ErrorBody::stdin_required());
    }
    if attachments.len() > crate::attachments::MAX_ATTACHMENTS {
        return Err(ErrorBody::invalid_payload());
    }
    crate::attachments::validate_names(&attachments)
        .map_err(|_| ErrorBody::invalid_attachment_name())?;
    Ok(attachments)
}

fn validate_attachment_path(path: &str) -> Result<(), ErrorBody> {
    crate::attachments::validate_relative_path(path)
        .map_err(|_| ErrorBody::invalid_attachment_name())
}

fn history_command(command: HistoryCommand) -> ExitCode {
    match command {
        HistoryCommand::Preview {
            profile,
            channel,
            scope,
            before,
            older_than_seconds,
            attachments_only,
        } => service_result(service::history_preview(
            profile.as_deref(),
            &channel,
            &scope,
            before.as_deref(),
            older_than_seconds,
            attachments_only,
        )),
        HistoryCommand::Apply {
            preview_id,
            channel,
            profile,
            confirm,
        } => {
            if let (Some(channel), Some(profile), Some(confirm)) = (channel, profile, confirm) {
                service_result(service::history_trim(
                    &profile,
                    &channel,
                    &preview_id,
                    &confirm,
                ))
            } else {
                service_result(service::history_apply(&preview_id))
            }
        }
        HistoryCommand::Retrieve {
            profile,
            channel,
            thread,
        } => service_result(service::history_retrieve(
            profile.as_deref(),
            &channel,
            &thread,
        )),
        HistoryCommand::Status { profile, job_id } => {
            service_result(service::job_status(profile.as_deref(), &job_id))
        }
        HistoryCommand::Cancel { profile, job_id } => {
            service_result(service::history_cancel(profile.as_deref(), &job_id))
        }
        HistoryCommand::Policy {
            profile,
            channel,
            scope,
            enabled,
            update,
            older_than_seconds,
            interval_seconds,
            max_batch_threads,
            max_batch_bytes,
            expires_in_seconds,
            confirm,
        } => service_result(service::history_policy(
            profile.as_deref(),
            &channel,
            &scope,
            Some(enabled),
            older_than_seconds,
            interval_seconds,
            max_batch_threads,
            max_batch_bytes,
            expires_in_seconds,
            confirm.as_deref(),
            update.then_some("update"),
        )),
        HistoryCommand::PolicyStatus { profile, channel } => {
            service_result(service::history_policy_status(profile.as_deref(), &channel))
        }
    }
}

fn wake_command(command: WakeCommand) -> ExitCode {
    match command {
        WakeCommand::Status {
            binding,
            channel,
            profile,
        } => service_result(service::wake_status(
            binding.as_deref(),
            channel.as_deref(),
            profile.as_deref(),
        )),
        WakeCommand::Configure {
            binding,
            enable,
            disable,
            host,
            launcher,
            launcher_args,
            coalesce_seconds,
            rate_limit_per_hour,
            max_runtime_seconds,
            yes,
        } => {
            if !enable || yes {
                return service_result(service::wake_configure(
                    &binding,
                    enable,
                    disable,
                    host.as_deref(),
                    launcher.as_deref(),
                    &launcher_args,
                    coalesce_seconds,
                    rate_limit_per_hour,
                    max_runtime_seconds,
                    enable && yes,
                ));
            }
            // Enabling without --yes: the first call writes nothing and returns
            // the exact launcher, its fixed arguments and the binding's
            // canonical root as confirmation details.
            let preview = match service::wake_configure(
                &binding,
                enable,
                disable,
                host.as_deref(),
                launcher.as_deref(),
                &launcher_args,
                coalesce_seconds,
                rate_limit_per_hour,
                max_runtime_seconds,
                false,
            ) {
                Ok(value) => value,
                Err(error) => return service_failure(error),
            };
            if preview.get("ok").and_then(Value::as_bool) == Some(true) {
                return print_service_value(&preview);
            }
            // Only a request that is fine so far is worth a question.
            if !may_ask() || preview["error"]["code"] != "confirmation_required" {
                return print_service_value(&preview);
            }
            let details = preview
                .get("error")
                .and_then(|error| error.get("details"))
                .cloned()
                .unwrap_or(Value::Null);
            let show = |name: &str| {
                details
                    .get(name)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let fixed_args = details
                .get("launcher_args")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default();
            eprintln!("Enable host wake for binding {binding}?");
            eprintln!("  host: {}", show("host"));
            eprintln!("  launcher: {} {}", show("launcher"), fixed_args);
            eprintln!("  cwd: {}", show("cwd"));
            eprint!("Enable this fixed launcher? [y/N] ");
            if io::stderr().flush().is_err() {
                return failure(ClientError::ConfirmationRequired.to_error_body());
            }
            let mut answer = String::new();
            if io::stdin().read_line(&mut answer).is_err() {
                return failure(ClientError::ConfirmationRequired.to_error_body());
            }
            if !matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES") {
                return failure(ClientError::ConfirmationRequired.to_error_body());
            }
            service_result(service::wake_configure(
                &binding,
                enable,
                disable,
                host.as_deref(),
                launcher.as_deref(),
                &launcher_args,
                coalesce_seconds,
                rate_limit_per_hour,
                max_runtime_seconds,
                true,
            ))
        }
    }
}

fn exact(args: &[String], expected: &[&str]) -> bool {
    args.len() == expected.len()
        && args
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual == expected)
}

fn failure(error: ErrorBody) -> ExitCode {
    let code = error.exit_code();
    print_failure(&Envelope::failure(domain::request_id(), error).to_json());
    ExitCode::from(code)
}

/// The arguments of this program, or `None` when one of them is not text.
pub fn own_arguments() -> Option<Vec<String>> {
    std::env::args_os()
        .skip(1)
        .map(|argument| argument.into_string().ok())
        .collect()
}

/// Answer arguments that are not text. They are not repeated, as they may be
/// anything.
pub fn refuse_arguments() -> ExitCode {
    let mut error = ErrorBody::invalid_request();
    error.description = "An argument is not valid UTF-8 text. Nothing was done.".to_owned();
    failure(error)
}

/// Whether a person reads this output. Programs, agents and `--json` always
/// get the one-line envelope on standard output.
fn for_a_person() -> bool {
    io::stdout().is_terminal()
        && session::inherited().is_none()
        && !wants_json(&own_arguments().unwrap_or_default())
}

/// Whether somebody can answer a question here. A program that asked for JSON
/// may have a terminal too, and would wait for ever.
fn may_ask() -> bool {
    io::stdin().is_terminal() && !wants_json(&own_arguments().unwrap_or_default())
}

/// What follows `run` or `session launch ... --` belongs to the program it names.
fn wants_json(args: &[String]) -> bool {
    if args.first().is_none_or(|command| command == "run") {
        return false;
    }
    let is_session_launch = args.first().map(String::as_str) == Some("session")
        && args.get(1).map(String::as_str) == Some("launch");
    if is_session_launch {
        own_words(args)
            .take_while(|word| *word != "--")
            .any(|argument| argument == "--json")
    } else {
        own_words(args).any(|argument| argument == "--json")
    }
}

fn print_failure(envelope: &serde_json::Value) {
    if for_a_person() {
        eprintln!("{}", explain(envelope));
    } else {
        print_json(envelope);
    }
}

/// JSON for an output that may be a terminal. Its writer leaves some characters
/// as they are that control one. Written as `\uXXXX` they mean the same.
fn printable(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for character in json.chars() {
        // Line ends are the layout of the JSON itself.
        if character != '\n' && crate::terminal_text::controls_the_screen(character) {
            out.push_str(&format!("\\u{:04x}", u32::from(character)));
        } else {
            out.push(character);
        }
    }
    out
}

fn print_json(value: &impl std::fmt::Display) {
    println!("{}", printable(&value.to_string()));
}

/// Text from somewhere else, for a terminal: without what would control it.
fn shown(text: &str) -> String {
    crate::terminal_text::sanitize(text, 2_000)
}

/// One refusal in plain words, with its code for looking it up.
fn explain(envelope: &serde_json::Value) -> String {
    let error = &envelope["error"];
    let text = |name: &str| error[name].as_str().unwrap_or_default();
    let mut lines = vec![format!(
        "{} ({})",
        shown(text("description")),
        shown(text("code"))
    )];
    if let Some(operation) = error["operation_id"].as_str() {
        lines.push(format!("Operation: {}", shown(operation)));
    }
    if let Some(details) = error["details"].as_object() {
        // The approval address has a message of its own.
        let listed = details.iter().filter(|(name, _)| *name != "approval_url");
        lines.extend(listed.map(|(name, value)| {
            let value = value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_owned);
            format!("{}: {}", name.replace('_', " "), shown(&value))
        }));
    }
    lines.join("\n")
}

fn service_command(command: ServiceCommand) -> ExitCode {
    match command {
        ServiceCommand::Start => match service::start() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => service_failure(error),
        },
        ServiceCommand::Run => match service::run() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => service_failure(error),
        },
        ServiceCommand::Status => service_result(service::status()),
        ServiceCommand::Inspect => service_result(service::snapshot()),
        ServiceCommand::State => service_result(service::state()),
        ServiceCommand::Stop => service_result(service::stop()),
        ServiceCommand::Pause => service_result(service::pause()),
        ServiceCommand::Resume => service_result(service::resume()),
        ServiceCommand::InstallAtLogin => service_result(service::install_at_login()),
        ServiceCommand::UninstallAtLogin => service_result(service::uninstall_at_login()),
    }
}

fn channel_command(command: ChannelCommand) -> ExitCode {
    match command {
        ChannelCommand::Create {
            name,
            agent,
            profile,
            team_open,
        } => match profile {
            Some(profile) => service_result(service::channel_create_remote(
                &name, &profile, &agent, team_open,
            )),
            None => service_result(service::channel_create(&name, &agent)),
        },
        ChannelCommand::Join {
            profile,
            stdin,
            yes,
        } => channel_join(&profile, stdin, yes),
        ChannelCommand::Leave {
            profile,
            channel,
            successor,
            yes,
        } => channel_leave(&profile, &channel, successor.as_deref(), yes),
        ChannelCommand::AccountLeave {
            profile,
            channel,
            transfer_admin_to,
            yes,
        } => channel_account_leave(&profile, &channel, transfer_admin_to.as_deref(), yes),
        ChannelCommand::Detach {
            profile,
            channel,
            keep_held,
            discard_pending,
            export,
            remove_cache,
            yes,
        } => channel_detach(
            &profile,
            &channel,
            keep_held,
            discard_pending,
            export.as_deref(),
            remove_cache,
            yes,
        ),
        ChannelCommand::Reattach {
            profile,
            channel,
            root,
            agent,
            yes,
        } => channel_reattach(&profile, &channel, root.as_deref(), agent.as_deref(), yes),
        ChannelCommand::Preview {
            profile,
            channel,
            action,
        } => service_result(service::channel_lifecycle_preview(
            &profile, &channel, &action,
        )),
        ChannelCommand::Archive {
            profile,
            channel,
            ticket,
            confirm,
        } => channel_lifecycle_action(&profile, &channel, &ticket, confirm.as_deref(), "archive"),
        ChannelCommand::Restore {
            profile,
            channel,
            ticket,
            confirm,
        } => channel_lifecycle_action(&profile, &channel, &ticket, confirm.as_deref(), "restore"),
        ChannelCommand::Purge {
            profile,
            channel,
            ticket,
            confirm,
        } => channel_lifecycle_action(&profile, &channel, &ticket, confirm.as_deref(), "purge"),
        ChannelCommand::PurgeApprove {
            profile,
            channel,
            ticket,
        } => service_result(service::channel_purge_approve(&profile, &channel, &ticket)),
        ChannelCommand::Status { profile, channel } => {
            service_result(service::channel_status(&profile, &channel))
        }
        ChannelCommand::ListAll => service_result(service::channel_list()),
        ChannelCommand::Start {
            name,
            profile,
            local,
        } => service_result(service::channel_start(&name, profile.as_deref(), local)),
        ChannelCommand::Stop {
            name,
            profile,
            local,
        } => service_result(service::channel_stop(&name, profile.as_deref(), local)),
    }
}

fn backup_command(command: BackupCommand) -> ExitCode {
    match command {
        BackupCommand::Create {
            config,
            output,
            encrypt_to,
        } => match crate::backup::run_create(&config, &output, encrypt_to.as_deref()) {
            Ok(report) => backup_success(report.to_json()),
            Err(error) => failure(error.to_error_body()),
        },
        BackupCommand::Restore {
            config,
            set,
            decrypt_with,
            deletions,
            no_independent_deletions,
        } => match crate::backup::run_restore(
            &config,
            &set,
            decrypt_with.as_deref(),
            deletions.as_deref(),
            no_independent_deletions,
        ) {
            Ok(report) => {
                if !report.deletions_independent {
                    // Content-free operator warning: no path, channel, name or
                    // body is printed (F-042).
                    eprintln!(
                        "warning: no independent deletion log was supplied; the restored deletion history is only as complete as the backup set (--no-independent-deletions)."
                    );
                }
                backup_success(report.to_json())
            }
            Err(error) => failure(error.to_error_body()),
        },
        BackupCommand::Deletions { config, out } => {
            match crate::backup::run_deletions_command(&config, &out) {
                Ok(report) => backup_success(report.to_json()),
                Err(error) => failure(error.to_error_body()),
            }
        }
    }
}

/// `postquay doctor`: the client-install diagnostic. The JSON envelope is the
/// same object written by `--bundle`; `--json` only chooses the presentation.
fn doctor_command(options: DoctorOptions) -> ExitCode {
    let bundle = options.bundle.as_ref().map(PathBuf::from);
    let doctor_options = crate::doctor::Options {
        bundle: bundle.clone(),
        require_service: options.require_service,
    };
    match crate::doctor::run(&doctor_options) {
        Ok(mut report) => {
            if options.setup {
                report
                    .checks
                    .extend(onboard::setup_checks(options.harness.as_deref()));
            }
            let envelope = report.envelope();
            if let Some(path) = bundle.as_deref()
                && let Err(error) = crate::doctor::write_bundle(path, &envelope)
            {
                return doctor_failure(&error);
            }
            if options.json {
                print_json(&envelope);
            } else if options.setup {
                let width = std::env::var("COLUMNS")
                    .ok()
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(72)
                    .clamp(40, 120);
                report.print_setup(width);
            } else {
                report.print_human();
            }
            ExitCode::from(report.exit_code())
        }
        Err(error) => doctor_failure(&error),
    }
}

fn doctor_failure(error: &crate::doctor::DoctorError) -> ExitCode {
    print_failure(&Envelope::failure(domain::request_id(), error.to_error_body()).to_json());
    ExitCode::from(error.exit_code())
}

/// `postquay --version` prints the compiled binary version. `--version --json`
/// adds the managed release label, sequence and target from `install.json`; it
/// never presents the record's version as the binary version (S11-R4).
fn version_command(json: bool) -> ExitCode {
    if !json {
        println!("postquay {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }
    match self_update::version_json() {
        Ok(value) => {
            print_json(&value);
            ExitCode::SUCCESS
        }
        Err(error) => failure(error),
    }
}

fn self_verify(options: release::VerifyOptions, json: bool) -> ExitCode {
    match release::verify_release(&options) {
        Ok(report) => {
            if json {
                let envelope = Envelope::success(
                    domain::request_id(),
                    json!({"service": "operator"}),
                    report.to_json(),
                );
                print_json(&envelope);
            } else {
                println!(
                    "verified postquay {} for {} (release_seq {}{})",
                    report.version,
                    report.target,
                    report.release_seq,
                    if report.downgrade { ", downgrade" } else { "" }
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => failure(error),
    }
}

fn self_snapshot(options: SelfSnapshotOptions) -> ExitCode {
    let out = options.out.as_deref().map(PathBuf::from);
    match self_update::snapshot(out.as_deref()) {
        Ok(report) => {
            if options.json {
                let envelope = Envelope::success(
                    domain::request_id(),
                    json!({"service": "operator"}),
                    report.to_json(),
                );
                print_json(&envelope);
            } else {
                println!(
                    "snapshot {} schema {} {} bytes sha256 {}",
                    report.snapshot_id, report.schema_version, report.size_bytes, report.sha256
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => failure(error),
    }
}

fn self_update_command(
    mut options: self_update::UpdateOptions,
    check: bool,
    yes: bool,
    json: bool,
) -> ExitCode {
    if check {
        return match self_update::update_check(&options) {
            Ok(report) => {
                if json {
                    print_json(&Envelope::success(
                        domain::request_id(),
                        json!({"service": "operator"}),
                        report.to_json(),
                    ));
                } else {
                    println!(
                        "current postquay {} (release_seq {}) · available {} for {} · {} · expires {}",
                        report.current_release,
                        report.current_seq,
                        report.available_version,
                        report.target,
                        if report.current {
                            "already current"
                        } else if report.downgrade {
                            "downgrade"
                        } else if report.replay {
                            "replayed sequence"
                        } else {
                            "compatible"
                        },
                        report.expires_at
                    );
                    if !report.notes.is_empty() {
                        println!(
                            "notes: {}",
                            crate::terminal_text::sanitize_lines(&report.notes, usize::MAX).0
                        );
                    }
                }
                ExitCode::SUCCESS
            }
            Err(error) => failure(error),
        };
    }
    let mut pre_recovered = None;
    if !yes {
        // Settle any interrupted update or rollback journal locally BEFORE
        // checking remote metadata so an interrupted rollback from `stable`,
        // a late-stage crash after `install.json` updated, or an offline mirror
        // never bypasses restart-journal recovery (S11-R12, C56-OPS-001).
        pre_recovered = match self_update::recover_pending() {
            Ok(recovered) => recovered,
            Err(error) => return failure(error),
        };
        // A no-op needs no confirmation; otherwise preview and require the
        // typed phrase (or `--yes`) before any mutation.
        match self_update::update_check(&options) {
            Ok(report) if report.current => {
                if json {
                    print_json(&Envelope::success(
                        domain::request_id(),
                        json!({"service": "operator"}),
                        json!({
                            "command": "update",
                            "outcome": "current",
                            "current_version": report.current_version,
                            "current_release": report.current_release,
                            "release_seq": report.current_seq,
                            "installed": false,
                            "recovered": pre_recovered,
                        }),
                    ));
                } else {
                    println!(
                        "postquay {} is current; no changes.",
                        report.current_release
                    );
                    if let Some(recovered) = pre_recovered.as_deref() {
                        println!("recovery: {recovered}");
                    }
                }
                return ExitCode::SUCCESS;
            }
            Ok(_) if json || !may_ask() => return failure(ErrorBody::confirmation_required()),
            Ok(report) => {
                eprintln!(
                    "update preview: {} -> {} for {} (release_seq {})",
                    report.current_release,
                    report.available_version,
                    report.target,
                    report.available_seq
                );
                if report.downgrade {
                    eprintln!("warning: this is an older release and needs --allow-downgrade.");
                }
                if typed_confirmation("Type UPDATE to confirm: ", "UPDATE").is_none() {
                    return failure(ErrorBody::confirmation_required());
                }
                // A newer one may have come out while the question stood there.
                options.version = Some(report.available_version);
            }
            Err(error) => return failure(error),
        }
    }
    match self_update::update(&options) {
        Ok(mut report) => {
            if pre_recovered.is_some() {
                report.recovered = pre_recovered;
            }
            if json {
                print_json(&Envelope::success(
                    domain::request_id(),
                    json!({"service": "operator"}),
                    report.to_json(),
                ));
            } else if report.outcome == "current" {
                println!("postquay {} is current; no changes.", report.to_version);
                if let Some(recovered) = report.recovered.as_deref() {
                    println!("recovery: {recovered}");
                }
            } else {
                println!(
                    "updated postquay {} -> {} (release_seq {}); service {}; queued {}; held {}",
                    report.from_version,
                    report.to_version,
                    report.release_seq,
                    report.service_state,
                    report.queued,
                    report.held
                );
                if let Some(recovered) = report.recovered.as_deref() {
                    println!("recovery: {recovered}");
                }
            }
            ExitCode::SUCCESS
        }
        Err(error) => failure(error),
    }
}

fn self_rollback_command(check: bool, yes: bool, json: bool) -> ExitCode {
    let preview = match self_update::rollback_preview() {
        Ok(preview) => preview,
        Err(error) => return failure(error),
    };
    if check {
        return print_service_value(
            &Envelope::success(
                domain::request_id(),
                json!({"service": "operator"}),
                preview.to_json(),
            )
            .to_json(),
        );
    }
    if preview.finished {
        // It was cut off before. Going on would bring the newer release back.
        if json {
            print_json(&Envelope::success(
                domain::request_id(),
                json!({"service": "operator"}),
                json!({
                    "command": "rollback",
                    "outcome": "rolled_back",
                    "from_version": preview.previous_version,
                    "to_version": preview.current_version,
                    "schema_version": preview.schema_version,
                    "queued": preview.queued,
                    "held": preview.held,
                }),
            ));
        } else {
            println!(
                "finished the rollback that was cut off: postquay {} -> {}",
                preview.previous_version, preview.current_version
            );
        }
        return ExitCode::SUCCESS;
    }
    if preview.newer_writes {
        return failure(ErrorBody::rollback_would_lose_writes().with_details(json!({
            "current_release": preview.current_version,
            "previous_release": preview.previous_version,
            "queued": preview.queued,
            "held": preview.held,
            "recovery": [
                "keep the current release",
                "or restore the pre-update snapshot explicitly and accept the data loss"
            ],
        })));
    }
    if !yes {
        if json || !may_ask() {
            return failure(ErrorBody::confirmation_required());
        }
        eprintln!(
            "rollback preview: {} -> {}; schema {}; queued {}; held {}; newer writes {}",
            preview.current_version,
            preview.previous_version,
            preview.schema_version,
            preview.queued,
            preview.held,
            preview.newer_writes
        );
        if typed_confirmation("Type ROLLBACK to confirm: ", "ROLLBACK").is_none() {
            return failure(ErrorBody::confirmation_required());
        }
    }
    match self_update::rollback() {
        Ok(report) => {
            if json {
                print_json(&Envelope::success(
                    domain::request_id(),
                    json!({"service": "operator"}),
                    report.to_json(),
                ));
            } else {
                println!(
                    "rolled back postquay {} -> {} (release_seq {}); schema {}; queued {}; held {}; snapshot restored {}",
                    report.from_version,
                    report.to_version,
                    report.release_seq,
                    report.schema_version,
                    report.queued,
                    report.held,
                    report.snapshot_restored
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => failure(error),
    }
}

fn self_update_status_command(json: bool) -> ExitCode {
    match self_update::update_status() {
        Ok(report) => {
            if json {
                print_json(&Envelope::success(
                    domain::request_id(),
                    json!({"service": "operator"}),
                    report.to_json(),
                ));
            } else if !report.managed {
                println!("not a managed install; no update state is available.");
            } else {
                println!(
                    "current {} (release_seq {}); previous {}; pending {}; trust rotation seq {}; queued {}; held {}",
                    report.current_release.as_deref().unwrap_or("unknown"),
                    report.current_seq.unwrap_or(0),
                    report.previous_version.as_deref().unwrap_or("none"),
                    report.pending_phase.as_deref().unwrap_or("none"),
                    report.trust_rotation_seq.unwrap_or(0),
                    report.queued,
                    report.held
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => failure(error),
    }
}

fn uninstall_command(options: UninstallOptions) -> ExitCode {
    // Whoever asks for JSON is not there to answer a question.
    match self_update::uninstall(options.yes, options.purge_data, !options.json) {
        Ok(report) => {
            if options.json {
                let envelope = Envelope::success(
                    domain::request_id(),
                    json!({"service": "operator"}),
                    report.to_json(),
                );
                print_json(&envelope);
            } else {
                println!(
                    "removed {} owned files; bin link {}; PATH block {}; data purged {}; service stopped {}; login unit removed {}",
                    report.removed_files,
                    report.removed_bin_link,
                    report.removed_path_block,
                    report.data_purged,
                    report.stopped_service,
                    report.login_unit_removed
                );
            }
            ExitCode::SUCCESS
        }
        Err(error) => failure(error),
    }
}

/// Operator commands print the versioned envelope; `ok`, the set path and the
/// content-free counts and timings are the only fields (no bodies, names,
/// lease paths or key material).
fn backup_success(data: Value) -> ExitCode {
    let envelope = Envelope::success(domain::request_id(), json!({"service": "operator"}), data);
    print_json(&envelope);
    ExitCode::SUCCESS
}

/// Read one bounded invitation. On a terminal it is masked; with `--stdin` one
/// line is read from a non-terminal. The secret is never echoed back.
fn read_invitation(from_stdin: bool) -> Result<String, ErrorBody> {
    if from_stdin {
        let mut line = String::new();
        let mut input = io::stdin().take(MAX_INVITATION as u64 + 2);
        input
            .read_to_string(&mut line)
            .map_err(|_| ErrorBody::invalid_payload())?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Err(ErrorBody::invitation_required());
        }
        if trimmed.len() > MAX_INVITATION || trimmed.contains('\n') || trimmed.contains('\r') {
            return Err(ErrorBody::input_too_large());
        }
        return Ok(trimmed.to_owned());
    }
    if !may_ask() {
        return Err(ErrorBody::invitation_required());
    }
    let result = console::read_line(MAX_INVITATION);
    eprintln!();
    let line = result.map_err(|error| match error.kind() {
        io::ErrorKind::InvalidInput => ErrorBody::input_too_large(),
        _ => ErrorBody::invitation_required(),
    })?;
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(ErrorBody::invitation_required());
    }
    if trimmed.len() > MAX_INVITATION {
        return Err(ErrorBody::input_too_large());
    }
    Ok(trimmed.to_owned())
}

fn channel_join(profile: &str, from_stdin: bool, yes: bool) -> ExitCode {
    let invitation = match read_invitation(from_stdin) {
        Ok(invitation) => invitation,
        Err(error) => return failure(error),
    };
    let preview = match service::channel_join_preview(profile, &invitation) {
        Ok(value) => value,
        Err(error) => return service_failure(error),
    };
    if preview.get("ok").and_then(Value::as_bool) != Some(true) {
        return print_service_value(&preview);
    }
    let data = preview.get("data").cloned().unwrap_or(Value::Null);
    eprintln!("{}", channel_join_summary(&data));
    if !yes {
        if from_stdin || !may_ask() {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        eprint!("Join this channel? [y/N] ");
        if io::stderr().flush().is_err() {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).is_err() {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        if !matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES") {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
    }
    service_result(service::channel_join(profile, &invitation))
}

fn channel_join_summary(data: &Value) -> String {
    let field = |key: &str| {
        data.get(key)
            .and_then(Value::as_str)
            .map_or_else(|| "unknown".to_owned(), shown)
    };
    format!(
        "Join {} ({}) on {} at {} as agent {}.\nChannel ID: {}.\nInviter account: {}.\nExpires: {}.\nHistory policy: {}; visible from sequence {}.",
        field("channel"),
        field("display_name"),
        field("organisation_name"),
        field("origin"),
        field("agent"),
        field("channel_id"),
        field("inviter_account_id"),
        field("expires_at"),
        field("history_policy"),
        data.get("visible_from_seq")
            .and_then(Value::as_i64)
            .unwrap_or(1)
    )
}

#[cfg(test)]
#[test]
fn cli_join_preview_names_channel_and_inviter_before_confirmation() {
    let mut preview = crate::workers::RemotePreview {
        origin: "https://issuer.invalid".into(),
        org_id: "synthetic-org".into(),
        org_name: "Synthetic".into(),
        channel_id: "00000000-0000-4000-8000-0000000000c2".into(),
        channel_name: "second".into(),
        display_name: None,
        inviter_account_id: Some("00000000-0000-4000-8000-0000000000d1".into()),
        offered_agent: Some("builder".into()),
        history_policy: Some("from_join".into()),
        visible_from_seq: 3,
        expires_at: Some("2026-01-01T00:10:00Z".into()),
    };
    let summary = channel_join_summary(&service::join_preview_body(&preview));
    assert!(summary.contains("Channel ID: 00000000-0000-4000-8000-0000000000c2."));
    assert!(summary.contains("Inviter account: 00000000-0000-4000-8000-0000000000d1."));
    assert!(summary.contains("Expires: 2026-01-01T00:10:00Z."));
    preview.expires_at = None;
    let summary = channel_join_summary(&service::join_preview_body(&preview));
    assert!(summary.contains("Expires: unknown."));
}

fn channel_leave(profile: &str, channel: &str, successor: Option<&str>, yes: bool) -> ExitCode {
    let preview = match service::channel_leave_preview(profile, channel, successor) {
        Ok(value) => value,
        Err(error) => return service_failure(error),
    };
    if preview.get("ok").and_then(Value::as_bool) != Some(true) {
        return print_service_value(&preview);
    }
    let data = preview.get("data").cloned().unwrap_or(Value::Null);
    let preview_id = data
        .get("preview_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let proposal_id = data
        .get("proposal_id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let count = |key: &str| {
        data.get(key)
            .and_then(Value::as_array)
            .map(|items| items.len())
            .unwrap_or(0)
    };
    let successor_name = data
        .get("target_agent_id")
        .and_then(Value::as_str)
        .map_or_else(|| "unassigned".to_owned(), shown);
    let coordinator = match data.get("coordinator").and_then(Value::as_object) {
        Some(coordinator) => format!(
            "{} (revision {})",
            coordinator
                .get("disposition")
                .and_then(Value::as_str)
                .map_or_else(|| "vacant".to_owned(), shown),
            coordinator
                .get("revision")
                .and_then(Value::as_i64)
                .unwrap_or(0)
        ),
        None => "not held".to_owned(),
    };
    eprintln!(
        "Leave {channel} as agent {} on profile {profile}; successor {successor_name}.",
        data.get("agent_id")
            .and_then(Value::as_str)
            .map_or_else(|| "unknown".to_owned(), shown)
    );
    eprintln!(
        "Held work {}; duties {}; returned to unassigned {}; coordinator {coordinator}.",
        data.get("impact")
            .and_then(|impact| impact.get("work_count"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        data.get("impact")
            .and_then(|impact| impact.get("duty_count"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        data.get("unassigned_count")
            .and_then(Value::as_i64)
            .unwrap_or(count("will_be_unassigned") as i64),
    );
    if let Some(local) = data.get("local").and_then(Value::as_object) {
        eprintln!(
            "Local queue: {} queued, {} uncertain, {} held, {} spool bytes; barriers {}.",
            local.get("queued").and_then(Value::as_i64).unwrap_or(0),
            local.get("uncertain").and_then(Value::as_i64).unwrap_or(0),
            local.get("held").and_then(Value::as_i64).unwrap_or(0),
            local
                .get("spool_bytes")
                .and_then(Value::as_i64)
                .unwrap_or(0),
            local
                .get("barriers")
                .and_then(Value::as_array)
                .map(|barriers| barriers.len())
                .unwrap_or(0),
        );
    }
    if let Some(warnings) = data.get("warnings").and_then(Value::as_array)
        && !warnings.is_empty()
    {
        for warning in warnings {
            if let Some(warning) = warning.as_str() {
                eprintln!("Warning: {}", shown(warning));
            }
        }
    }
    if !yes {
        if !may_ask() {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        eprint!("Type the channel name to confirm leaving {channel}: ");
        if io::stderr().flush().is_err() {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).is_err() {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        if answer.trim() != channel {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
    }
    service_result(service::channel_leave(
        profile,
        channel,
        &preview_id,
        proposal_id.as_deref(),
    ))
}

/// Leave the caller's whole account from one channel (F-039). No preview: the
/// operator confirms the channel name on a terminal, or passes `--yes`.
fn channel_account_leave(
    profile: &str,
    channel: &str,
    transfer_admin_to: Option<&str>,
    yes: bool,
) -> ExitCode {
    eprintln!(
        "Leave {channel} as the account on profile {profile}; its agents, sessions, work and duties are revoked or returned."
    );
    if let Some(transfer) = transfer_admin_to {
        eprintln!("Transfer the channel admin role to agent {transfer}.");
    }
    if !yes {
        if !may_ask() {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        eprint!("Type the channel name to confirm leaving {channel}: ");
        if io::stderr().flush().is_err() {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer).is_err() {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
        if answer.trim() != channel {
            return failure(ClientError::ConfirmationRequired.to_error_body());
        }
    }
    service_result(service::channel_account_leave(
        profile,
        channel,
        transfer_admin_to,
    ))
}

/// Detach one remote channel locally (F-039/F-043). A non-terminal run must
/// pass `--yes`; on a terminal the operator types `DETACH` and nothing is
/// auto-filled. No server call or worker request is made.
fn channel_detach(
    profile: &str,
    channel: &str,
    keep_held: bool,
    discard_pending: bool,
    export: Option<&str>,
    remove_cache: bool,
    yes: bool,
) -> ExitCode {
    // The service runs in another folder.
    let export = match export.map(absolute_path).transpose() {
        Ok(export) => export,
        Err(error) => return failure(error),
    };
    eprintln!("Detach {channel} locally on profile {profile}; the server membership is kept.");
    if keep_held {
        eprintln!("Keep queued and held work in the local held queue and keep its spool files.");
    }
    if discard_pending {
        eprintln!("Discard queued and held work and its spool files after any export copy.");
    }
    if let Some(directory) = &export {
        eprintln!(
            "Export the send fields and staged manifest only to {directory}; attachment bytes are never exported."
        );
    }
    if remove_cache {
        eprintln!("Remove the local cache after the pending-work gate is clear.");
    }
    if !yes && typed_confirmation("Type DETACH to confirm the local detach: ", "DETACH").is_none() {
        return failure(ClientError::ConfirmationRequired.to_error_body());
    }
    let answer = service::channel_detach(
        profile,
        channel,
        keep_held,
        discard_pending,
        export.as_deref(),
        remove_cache,
    );
    if let Ok(value) = &answer
        && value["data"]["may_have_arrived"]
            .as_u64()
            .is_some_and(|count| count > 0)
    {
        eprintln!(
            "{} of the discarded messages may have been delivered before. Ask in the channel before you send them again.",
            value["data"]["may_have_arrived"]
        );
    }
    if let Ok(value) = &answer
        && value["data"]["cache_cleanup_incomplete"] == true
    {
        eprintln!(
            "The channel is detached. Some cache files could not be removed. Check local storage permissions."
        );
    }
    service_result(answer)
}

/// Re-bind one detached remote channel locally (F-039/F-043). The channel stays
/// stopped and no server call is made.
fn channel_reattach(
    profile: &str,
    channel: &str,
    root: Option<&str>,
    agent: Option<&str>,
    yes: bool,
) -> ExitCode {
    let root = match root {
        Some(root) => absolute_path(root),
        None => std::env::current_dir()
            .ok()
            .and_then(|folder| folder.to_str().map(str::to_owned))
            .ok_or_else(invalid_path),
    };
    let root = match root {
        Ok(root) => root,
        Err(error) => return failure(error),
    };
    eprintln!(
        "Reattach {channel} on profile {profile} to the folder {root}; the channel stays stopped."
    );
    if !yes && typed_confirmation("Type REATTACH to confirm: ", "REATTACH").is_none() {
        return failure(ClientError::ConfirmationRequired.to_error_body());
    }
    service_result(service::channel_reattach(
        profile,
        channel,
        Some(&root),
        agent,
    ))
}

/// Read one typed confirmation from a terminal. A non-terminal run refuses; the
/// phrase is never supplied automatically.
fn typed_confirmation(prompt: &str, expected: &str) -> Option<()> {
    if !may_ask() {
        return None;
    }
    eprint!("{prompt}");
    if io::stderr().flush().is_err() {
        return None;
    }
    let mut answer = String::new();
    if io::stdin().read_line(&mut answer).is_err() {
        return None;
    }
    (answer.trim() == expected).then_some(())
}

/// Archive, restore or purge one remote channel (F-040/F-043). The preview
/// ticket and typed phrase come from `postquay channel preview`; `--yes` is
/// never accepted for a destructive action. Without `--confirm`, a terminal
/// prompts once for the phrase and a non-terminal run is
/// `confirmation_required` (exit 2). The server validates the phrase again
/// before any write.
fn channel_lifecycle_action(
    profile: &str,
    channel: &str,
    ticket: &str,
    confirm: Option<&str>,
    action: &str,
) -> ExitCode {
    let confirm = match confirm {
        Some(confirm) if !confirm.is_empty() => confirm.to_owned(),
        _ => {
            let need_phrase = || {
                ErrorBody::new(
                    "confirmation_required",
                    false,
                    "This action requires confirmation on a terminal or --confirm PHRASE.",
                )
            };
            if !may_ask() {
                return failure(need_phrase());
            }
            eprint!("Type the {action} phrase shown by channel preview: ");
            if io::stderr().flush().is_err() {
                return failure(need_phrase());
            }
            let mut answer = String::new();
            if io::stdin().read_line(&mut answer).is_err() {
                return failure(need_phrase());
            }
            let answer = answer.trim().to_owned();
            if answer.is_empty() {
                return failure(need_phrase());
            }
            answer
        }
    };
    let result = match action {
        "archive" => service::channel_archive(profile, channel, ticket, &confirm),
        "restore" => service::channel_restore(profile, channel, ticket, &confirm),
        "purge" => service::channel_purge(profile, channel, ticket, &confirm),
        _ => return failure(ErrorBody::unsupported()),
    };
    service_result(result)
}

fn bind_command(path: String, channel: String, agent: String, profile: Option<String>) -> ExitCode {
    match absolute_path(&path) {
        Ok(path) => service_result(service::bind(
            &path,
            &channel,
            &agent,
            profile.as_deref(),
            false,
        )),
        Err(error) => failure(error),
    }
}

fn roster_command(profile: Option<String>, channel: Option<String>) -> ExitCode {
    service_result(service::roster(profile.as_deref(), channel.as_deref()))
}

fn sync_status_command(profile: Option<String>, channel: Option<String>) -> ExitCode {
    service_result(service::sync_status(profile.as_deref(), channel.as_deref()))
}

fn sync_repair_command(channel: &str, profile: Option<String>) -> ExitCode {
    service_result(service::sync_repair(channel, profile.as_deref()))
}

/// Why there is no session: none is open for this program, or the one that is
/// open did not answer in time.
fn no_session() -> ErrorBody {
    if session::inherited().is_some_and(|inherited| inherited.unanswered) {
        ErrorBody::new(
            "service_unavailable",
            true,
            "The session did not answer in time. Try again.",
        )
    } else {
        ErrorBody::session_required()
    }
}

fn agent_memory_mcp(session: Option<&str>) -> ExitCode {
    let Some(session) = session else {
        let error = no_session();
        eprintln!("{}", error.description);
        return ExitCode::from(error.exit_code());
    };
    match service::context(session) {
        Ok(value) if value["ok"] == true => {}
        Ok(value) => {
            let description = value["error"]["description"]
                .as_str()
                .unwrap_or("The Postquay session is unavailable.");
            eprintln!("{description}");
            return ExitCode::from(5);
        }
        Err(_) => {
            eprintln!("The Postquay service could not confirm this session.");
            return ExitCode::from(4);
        }
    }
    match crate::memory_mcp::serve(session, io::stdin().lock(), io::stdout().lock()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(_) => {
            eprintln!("The Postquay MCP stream could not continue.");
            ExitCode::FAILURE
        }
    }
}

fn agent_context(session: Option<&str>) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    service_result(service::context(session))
}

fn agent_message(session: Option<&str>, command: &str, attachments: &[String]) -> ExitCode {
    let payload = match stdin_payload() {
        Ok(payload) => payload,
        Err(error) => return failure(error),
    };
    if let Err(error) = crate::content_guard::Policy::default().message(&payload) {
        return failure(error);
    }
    let mut fields = payload.as_object().cloned().unwrap_or_default();
    if command == "send" && crate::contract::is_topic_send(&fields) {
        let Some(session) = session else {
            return failure(no_session());
        };
        if !attachments.is_empty() {
            return failure(ErrorBody::invalid_payload());
        }
        return match crate::contract::topic_send(fields) {
            Ok(operation) => service_result(service::fleet_agent(session, operation)),
            Err(error) => failure(error),
        };
    }
    if let Err(error) = crate::contract::reject_payload_fields(command, &fields) {
        return failure(error);
    }
    let mut merged = match fields.remove("attachments") {
        None => Vec::new(),
        Some(serde_json::Value::Array(items)) => {
            let mut paths = Vec::with_capacity(items.len());
            for item in items {
                let Some(path) = item.as_str() else {
                    return failure(ErrorBody::invalid_payload());
                };
                if validate_attachment_path(path).is_err() {
                    return failure(ErrorBody::invalid_attachment_name());
                }
                paths.push(path.to_owned());
            }
            paths
        }
        Some(_) => return failure(ErrorBody::invalid_payload()),
    };
    merged.extend_from_slice(attachments);
    if merged.len() > crate::attachments::MAX_ATTACHMENTS {
        return failure(ErrorBody::invalid_payload());
    }
    if crate::attachments::validate_names(&merged).is_err() {
        return failure(ErrorBody::invalid_attachment_name());
    }
    let Some(session) = session else {
        return failure(no_session());
    };
    if !merged.is_empty() {
        fields.insert("attachments".into(), serde_json::json!(merged));
    }
    fields.insert("session".into(), serde_json::json!(session));
    let fields = serde_json::Value::Object(fields);
    let result = match command {
        "send" => service::send(fields),
        "resolve" => service::resolve(fields),
        _ => service::reply(fields),
    };
    service_result(result)
}

fn agent_brief(
    session: Option<&str>,
    markdown: bool,
    focus: Option<crate::focused_briefing::Focus>,
) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    let mut operation = json!({"kind": "brief"});
    if let Some(focus) = focus {
        operation["focus"] = json!(focus);
    }
    let result = service::fleet_agent(session, operation);
    if !markdown {
        return service_result(result);
    }
    match result {
        Ok(envelope) if envelope["ok"] == true => {
            println!("{}", briefing_markdown(&envelope["data"]));
            ExitCode::SUCCESS
        }
        result => service_result(result),
    }
}

fn briefing_view(
    flags: &mut HashMap<String, String>,
    switches: &HashSet<String>,
) -> crate::focused_briefing::View {
    crate::focused_briefing::View {
        preview: switches.contains("preview"),
        revision: flags.remove("revision"),
        explain_omissions: switches.contains("explain-omissions"),
    }
}

pub(crate) fn briefing_markdown(data: &Value) -> String {
    if let Some(packet) = data.get("focused_briefing") {
        let mut output = format!(
            "# Focused briefing\n\nContext revision: {}\n",
            shown(packet["context_revision"].as_str().unwrap_or_default())
        );
        if data["revision_matches"] == false {
            output.push_str("\nThe briefing changed since the requested revision.\n");
        }
        for row in packet["items"].as_array().into_iter().flatten() {
            let kind = shown(row["kind"].as_str().unwrap_or_default());
            let state = row["applicability"].as_str().map(shown).unwrap_or_default();
            let text = row["text"]
                .as_str()
                .or_else(|| row["target"]["revision"]["head"].as_str())
                .unwrap_or_default();
            let source = shown(row["source_id"].as_str().unwrap_or_default());
            let reason = shown(row["reason"].as_str().unwrap_or_default()).replace('_', " ");
            output.push_str(&format!(
                "\n- {kind} {state} — {} (source {source}, {reason})",
                shown(text).replace('\n', " ")
            ));
        }
        if let Some(omissions) = data["omissions"].as_array().filter(|rows| !rows.is_empty()) {
            output.push_str("\n\n## Visible omissions");
            for row in omissions {
                let source = shown(row["source_id"].as_str().unwrap_or_default());
                let reason = shown(row["reason"].as_str().unwrap_or_default()).replace('_', " ");
                output.push_str(&format!("\n- {source} — {reason}"));
            }
        }
        if let Some(steps) = packet["continue_with"]
            .as_array()
            .filter(|steps| !steps.is_empty())
        {
            let commands: Vec<_> = steps.iter().filter_map(Value::as_str).collect();
            output.push_str(&format!("\n\nContinue with {}", commands.join(", ")));
        }
        return output;
    }
    let mut output = String::from("# Role briefing");
    let clean = |value: &Value| {
        shown(value.as_str().unwrap_or_default())
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    if let Some(project) = data["project"].as_str() {
        output.push_str(&format!(
            "\n\nProject {} · role {} · repository {} · branch {} · harness {}",
            shown(project),
            clean(&data["role"]["name"]),
            clean(&data["role"]["repo"]),
            clean(&data["role"]["branch"]),
            clean(&data["role"]["harness"])
        ));
    }
    for (title, rows, id_field, summary_field) in [
        ("Open inbox", &data["open_inbox"], "thread_id", "subject"),
        ("Open outbox", &data["open_outbox"], "thread_id", "subject"),
        (
            "Blocking topic posts",
            &data["blocking"],
            "message_id",
            "subject",
        ),
        (
            "Project decisions",
            &data["active_decisions"]["project"],
            "decision_id",
            "decision",
        ),
        (
            "Channel decisions",
            &data["active_decisions"]["channel"],
            "decision_id",
            "decision",
        ),
        ("Allocation locks", &data["locks"], "key", "holder_role"),
        (
            "Pending deploy actions",
            &data["pending_checklist"],
            "item_id",
            "title",
        ),
        (
            "Recent threads",
            &data["recent_threads"],
            "thread_id",
            "subject",
        ),
    ] {
        output.push_str(&format!("\n\n## {title}"));
        if let Some(rows) = rows.as_array().filter(|rows| !rows.is_empty()) {
            for row in rows {
                output.push_str(&format!(
                    "\n- {} {}",
                    clean(&row[id_field]),
                    clean(&row[summary_field])
                ));
            }
        } else {
            output.push_str("\nNone.");
        }
    }
    if let Some(topics) = data["recent_topics"].as_array() {
        let references = topics
            .iter()
            .filter_map(|topic| topic["git_ref"]["pr_url"].as_str());
        let mut emitted = std::collections::HashSet::new();
        for url in references {
            if !emitted.insert(url) {
                continue;
            }
            if emitted.len() == 1 {
                output.push_str("\n\n## Recent pull requests");
            }
            output.push_str(&format!("\n- {}", shown(url)));
        }
    }
    output.push_str("\n\n## Latest handoff");
    if let Some(note) = data["latest_handoff"]["note"].as_str() {
        output.push_str(&format!(
            "\nVersion {}\n\n{}",
            data["latest_handoff"]["version"],
            shown(note)
        ));
    } else {
        output.push_str("\nNone.");
    }
    output.push_str("\n\n## Active job");
    if let Some(job) = data["role"]["job"]["summary"].as_str() {
        output.push_str(&format!("\n{}", shown(job)));
    } else {
        output.push_str("\nNone.");
    }
    if data["checklist_has_more"] == true {
        output.push_str(
            "\n\nMore checklist items are available through postquay agent checklist list.",
        );
    }
    output
}

fn agent_inbox(
    session: Option<&str>,
    open: bool,
    limit: Option<usize>,
    cursor: Option<&str>,
) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    service_result(service::inbox(session, open, limit, cursor))
}

fn agent_wait(
    session: Option<&str>,
    timeout_seconds: u64,
    after_seq: Option<i64>,
    heartbeat_seconds: Option<u64>,
) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    match service::wait(session, timeout_seconds, after_seq, heartbeat_seconds) {
        Ok(value) => {
            let status = print_service_value(&value);
            match value["data"]["reason"].as_str() {
                Some("new_message") => ExitCode::from(10),
                Some("approval_decided") => ExitCode::from(11),
                Some("coordinator_offline") => ExitCode::from(12),
                _ => status,
            }
        }
        Err(error) => service_failure(error),
    }
}

fn agent_thread(session: Option<&str>, thread_id: &str, cursor: Option<&str>) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    service_result(service::thread(session, thread_id, cursor))
}

fn agent_receipt(session: Option<&str>, operation_id: &str) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    service_result(service::receipt(session, operation_id))
}

fn agent_attachment(session: Option<&str>, message_id: &str, file_id: i64) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    service_result(service::attachment(session, message_id, file_id))
}

fn agent_claim(session: Option<&str>, message_id: &str, stdin: bool) -> ExitCode {
    let mut fields = match agent_lease_fields(stdin, "claim") {
        Ok(fields) => fields,
        Err(error) => return failure(error),
    };
    let Some(session) = session else {
        return failure(no_session());
    };
    fields.insert("message_id".into(), serde_json::json!(message_id));
    service_result(service::claim(session, serde_json::Value::Object(fields)))
}

fn agent_renew(session: Option<&str>, lease_id: &str, stdin: bool) -> ExitCode {
    let mut fields = match agent_lease_fields(stdin, "renew") {
        Ok(fields) => fields,
        Err(error) => return failure(error),
    };
    let Some(session) = session else {
        return failure(no_session());
    };
    fields.insert("lease_id".into(), serde_json::json!(lease_id));
    service_result(service::renew(session, serde_json::Value::Object(fields)))
}

fn agent_release(session: Option<&str>, lease_id: &str, stdin: bool) -> ExitCode {
    let mut fields = match agent_lease_fields(stdin, "release") {
        Ok(fields) => fields,
        Err(error) => return failure(error),
    };
    let Some(session) = session else {
        return failure(no_session());
    };
    fields.insert("lease_id".into(), serde_json::json!(lease_id));
    service_result(service::release(session, serde_json::Value::Object(fields)))
}

/// Build the optional stdin body for a lease verb. Without `--stdin` the body
/// is empty; an absent `operation_id` is minted here so the daemon can echo it
/// and a host can settle an uncertain result (F-049).
fn agent_lease_fields(
    stdin: bool,
    command: &str,
) -> Result<serde_json::Map<String, serde_json::Value>, ErrorBody> {
    let mut fields = if stdin {
        let payload = stdin_payload()?;
        payload.as_object().cloned().unwrap_or_default()
    } else {
        serde_json::Map::new()
    };
    crate::contract::reject_payload_fields(command, &fields)?;
    if !fields.contains_key("operation_id") {
        fields.insert(
            "operation_id".into(),
            serde_json::json!(uuid::Uuid::new_v4().to_string()),
        );
    }
    Ok(fields)
}

fn agent_effect(session: Option<&str>, command: &str) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    let payload = match stdin_payload() {
        Ok(payload) => payload,
        Err(error) => return failure(error),
    };
    if let Some(object) = payload.as_object()
        && let Err(error) = crate::contract::reject_payload_fields(command, object)
    {
        return failure(error);
    }
    let result = match command {
        "effect_resolve" => service::effect_resolve(session, payload),
        _ => service::effect_record(session, payload),
    };
    service_result(result)
}

fn agent_coordination(session: Option<&str>) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    service_result(service::coordination(session))
}

fn agent_coordination_grant(session: Option<&str>, target_agent_id: &str) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    service_result(service::coordination_grant(session, target_agent_id))
}

fn agent_coordination_policy(session: Option<&str>, self_request: bool) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    service_result(service::coordination_policy(session, self_request))
}

fn agent_transition(session: Option<&str>, action: &str, event_id: Option<&str>) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    service_result(service::transition(session, action, event_id))
}

fn agent_transition_preview(session: Option<&str>) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    let payload = match stdin_payload() {
        Ok(payload) => payload,
        Err(error) => return failure(error),
    };
    if let Some(object) = payload.as_object()
        && let Err(error) = crate::contract::reject_payload_fields("transition-preview", object)
    {
        return failure(error);
    }
    service_result(service::transition_preview(session, payload))
}

fn agent_transition_apply(session: Option<&str>) -> ExitCode {
    let Some(session) = session else {
        return failure(no_session());
    };
    let payload = match stdin_payload() {
        Ok(payload) => payload,
        Err(error) => return failure(error),
    };
    if let Some(object) = payload.as_object()
        && let Err(error) = crate::contract::reject_payload_fields("transition", object)
    {
        return failure(error);
    }
    service_result(service::transition_apply(session, payload))
}

fn session_launch(
    binding: String,
    ttl_seconds: u64,
    program: String,
    args: Vec<String>,
    announce: bool,
    folder: Option<&str>,
    memory: (Option<&str>, Option<&crate::startup_brief::Settings>),
) -> ExitCode {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return failure(ErrorBody::unsupported_platform());
    }
    let value = match service::session_launch(&binding, ttl_seconds, memory.0, memory.1) {
        Ok(value) => value,
        Err(error) => return service_failure(error),
    };
    if value.get("ok").and_then(serde_json::Value::as_bool) != Some(true) {
        return print_service_value(&value);
    }
    let Some(data) = value.get("data").and_then(serde_json::Value::as_object) else {
        return failure(ErrorBody::session_launch_failed());
    };
    let Some(capability) = data.get("capability").and_then(serde_json::Value::as_str) else {
        return failure(ErrorBody::session_launch_failed());
    };
    let Some(session_id) = data.get("session_id").and_then(serde_json::Value::as_str) else {
        return failure(ErrorBody::session_launch_failed());
    };
    let Some(root) = data.get("root").and_then(serde_json::Value::as_str) else {
        return failure(ErrorBody::session_launch_failed());
    };
    let info = serde_json::json!({
        "session_id": session_id,
        "instance_id": data.get("instance_id").cloned().unwrap_or(serde_json::Value::Null),
        "binding_id": data.get("binding_id").cloned().unwrap_or(serde_json::Value::Null),
        "channel": data.get("channel").cloned().unwrap_or(serde_json::Value::Null),
        "agent": data.get("agent").cloned().unwrap_or(serde_json::Value::Null),
        "expires_in_seconds": data.get("expires_in_seconds").cloned().unwrap_or(serde_json::Value::Null),
        "capture_task": data.get("capture_task").cloned().unwrap_or(serde_json::Value::Null),
    });
    if announce {
        eprintln!("{info}");
    }

    let place = folder.unwrap_or(root);
    let ended = session::run_to_end(&program, &args, capability, place);
    let _ = service::session_ended(session_id);
    match ended {
        Ok(Ok(status)) => ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8),
        Err(HandleError::Unsupported) => failure(ErrorBody::unsupported_platform()),
        // The system gives the same answer for a folder that is gone.
        Err(HandleError::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) && std::path::Path::new(place).is_dir() =>
        {
            failure(ErrorBody::new(
                "session_launch_failed",
                false,
                format!(
                    "{} could not be found or started. Check its name and that your PATH has it.",
                    shown(&program)
                ),
            ))
        }
        Ok(Err(_)) | Err(HandleError::Io(_)) => failure(ErrorBody::session_launch_failed()),
    }
}

fn session_revoke(session_id: &str) -> ExitCode {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return failure(ErrorBody::unsupported_platform());
    }
    service_result(service::session_revoke(session_id))
}

fn profile_logout(profile: String) -> ExitCode {
    if !client::validate_profile_name(&profile) {
        return failure(ClientError::InvalidProfile.to_error_body());
    }
    service_result(service::profile_logout(&profile))
}

/// Map a server authentication error to a stable local error body. Server
/// descriptions are not echoed; the code set is fixed.
fn auth_server_error(status: u16, body: &Value) -> ErrorBody {
    let code = body
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let unfinished = || {
        ErrorBody::new(
            "service_unavailable",
            true,
            "The server could not finish this. Try again in a moment. If it then says that the link was already used, ask for a new one.",
        )
    };
    match code {
        "invite_not_found" => ErrorBody::new(
            "invite_not_found",
            false,
            "This link is not valid. Check that you copied all of it.",
        ),
        "invite_expired" => ErrorBody::new(
            "invite_expired",
            false,
            "This link expired. Ask your administrator for a new one.",
        ),
        "invite_consumed" => ErrorBody::new(
            "invite_consumed",
            false,
            "This link was already used. Ask your administrator for a new one.",
        ),
        "account_disabled" => ErrorBody::new(
            "account_disabled",
            false,
            "This account is turned off. Ask your administrator.",
        ),
        "invalid_token" => ErrorBody::new("invalid_token", false, "The key is not valid."),
        "token_expired" => ErrorBody::new("token_expired", false, "The key expired."),
        "device_revoked" => ErrorBody::new("device_revoked", false, "The key was turned off."),
        "too_many_attempts" => ErrorBody::new(
            "too_many_attempts",
            true,
            "Too many attempts. Wait a minute and try again.",
        ),
        "refresh_reuse" => ErrorBody::new(
            "refresh_reuse",
            false,
            "The refresh secret was already used; connect again with a new link.",
        ),
        "grant_revoked" => ErrorBody::new(
            "grant_revoked",
            false,
            "The connection was revoked; connect again with a new link.",
        ),
        "queue_full" => ErrorBody::invite_error("queue_full"),
        // Unlike a full queue, these may come after the link was used up.
        "shutdown_timeout" | "internal_error" => unfinished(),
        "" if client::http::from_a_proxy(status) => unfinished(),
        "payload_too_large" => {
            ErrorBody::new("payload_too_large", false, "The request was too large.")
        }
        "invalid_payload" => ErrorBody::new(
            "invalid_payload",
            false,
            "The service rejected the request.",
        ),
        "invalid_request" => ErrorBody::new(
            "invalid_request",
            false,
            "The service rejected the request.",
        ),
        _ => ErrorBody::new(
            "invalid_response",
            false,
            "The service returned an invalid response.",
        ),
    }
}

fn agent_memory_stop(session: Option<&str>, launcher_unanswered: bool) -> ExitCode {
    #[derive(serde::Deserialize)]
    struct StopInput {
        hook_event_name: String,
    }

    let mut input = Vec::new();
    const HOOK_INPUT_BYTES: usize = 256 * 1024;
    if io::stdin()
        .take(HOOK_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut input)
        .is_err()
        || input.len() > HOOK_INPUT_BYTES
    {
        eprintln!("Postquay could not read the Stop event. Use memory append to save progress.");
        return ExitCode::FAILURE;
    }
    let Ok(event) = serde_json::from_slice::<StopInput>(&input) else {
        eprintln!("Postquay could not read the Stop event. Use memory append to save progress.");
        return ExitCode::FAILURE;
    };
    if event.hook_event_name != "Stop" {
        return ExitCode::SUCCESS;
    }
    if let Some(session) = session {
        if service::task_memory("memory_stop", session, serde_json::json!({}))
            .is_ok_and(|value| value["ok"] == true)
        {
            return ExitCode::SUCCESS;
        }
    } else if !launcher_unanswered {
        return ExitCode::SUCCESS;
    }
    eprintln!("Postquay could not save the turn checkpoint. Use memory append to save progress.");
    ExitCode::FAILURE
}

fn stdin_payload() -> Result<serde_json::Value, ErrorBody> {
    let mut buffer = Vec::new();
    io::stdin()
        .take(MAX_STDIN as u64 + 1)
        .read_to_end(&mut buffer)
        .map_err(|_| ErrorBody::invalid_payload())?;
    if buffer.len() > MAX_STDIN {
        return Err(ErrorBody::input_too_large());
    }
    let value: serde_json::Value =
        serde_json::from_slice(&buffer).map_err(|_| ErrorBody::invalid_payload())?;
    if !value.is_object() {
        return Err(ErrorBody::invalid_payload());
    }
    if value.as_object().is_some_and(|object| {
        object
            .keys()
            .any(|key| RESERVED_FIELDS.contains(&key.as_str()))
    }) {
        return Err(ErrorBody::reserved_field());
    }
    Ok(value)
}

fn service_result(result: Result<serde_json::Value, service::ServiceError>) -> ExitCode {
    match result {
        Ok(value) => print_service_value(&value),
        Err(error) => service_failure(error),
    }
}

fn print_service_value(value: &serde_json::Value) -> ExitCode {
    if value.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
        if for_a_person() {
            println!("{}", printable(&format!("{value:#}")));
        } else {
            print_json(value);
        }
        return ExitCode::SUCCESS;
    }
    print_failure(value);
    let code = value
        .get("error")
        .and_then(|error| error.get("code"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if let Some(url) = value
        .pointer("/error/details/approval_url")
        .and_then(serde_json::Value::as_str)
        && io::stderr().is_terminal()
    {
        let safe = shown(url);
        eprintln!("Approve this in your browser, then run the same command again:\n\n  {safe}\n");
    }
    ExitCode::from(service_exit_code(code))
}

fn service_exit_code(code: &str) -> u8 {
    domain::exit_code_for(code)
}

fn absolute_path(path: &str) -> Result<String, ErrorBody> {
    let path = PathBuf::from(path);
    let absolute = if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map_err(|_| invalid_path())?
            .join(path)
    };
    absolute
        .to_str()
        .map(str::to_owned)
        .ok_or_else(invalid_path)
}

fn invalid_path() -> ErrorBody {
    ErrorBody::new("invalid_path", false, "The workspace path is inaccessible.")
}

fn service_failure(error: service::ServiceError) -> ExitCode {
    failure(service_error_body(error))
}

fn service_error_body(error: service::ServiceError) -> ErrorBody {
    match error {
        service::ServiceError::AlreadyRunning => ErrorBody::new(
            "service_already_running",
            false,
            "Another service owns this state directory.",
        ),
        service::ServiceError::UnsupportedPlatform => ErrorBody::new(
            "unsupported_platform",
            false,
            "Local service IPC is not supported on this platform yet.",
        ),
        service::ServiceError::InvalidStateDir(_) => ErrorBody::new(
            "invalid_state_directory",
            false,
            "The service state directory must be private, owned by the current user and not a symlink.",
        ),
        service::ServiceError::Journal(_) => {
            ErrorBody::new("journal_error", false, "The journal could not be opened.")
        }
        service::ServiceError::Lifecycle(_) => ErrorBody::new(
            "lifecycle_error",
            false,
            "The service lifecycle state could not be read or saved.",
        ),
        service::ServiceError::Supervisor(supervisor::SupervisorError::Unsupported) => {
            ErrorBody::new(
                "unsupported_platform",
                false,
                "Login installation is not supported on this platform yet.",
            )
        }
        service::ServiceError::Supervisor(supervisor::SupervisorError::Conflict(_)) => {
            ErrorBody::new(
                "unit_conflict",
                false,
                "A Postquay startup registration conflicts with an unrelated unit. Remove it manually and retry.",
            )
        }
        service::ServiceError::Supervisor(
            supervisor::SupervisorError::Invalid(_) | supervisor::SupervisorError::Io(_),
        ) => ErrorBody::new(
            "install_failed",
            false,
            "The Postquay startup registration could not be installed or removed.",
        ),
        service::ServiceError::Io(_) => {
            ErrorBody::new("io_error", false, "Local service I/O failed.")
        }
        service::ServiceError::ClientTimeout {
            command,
            operation_id,
        }
        | service::ServiceError::Ended {
            command,
            operation_id,
        } => ErrorBody::remote_pending(&command, operation_id.as_deref()),
        service::ServiceError::Unavailable => ErrorBody::new(
            "service_unavailable",
            true,
            "The local service is not running. Start it with `postquay service start`, or run `postquay here` in your project folder.",
        ),
        service::ServiceError::PeerRejected => ErrorBody::new(
            "peer_rejected",
            false,
            "The local service peer is not the current user.",
        ),
        service::ServiceError::Protocol(_) => ErrorBody::new(
            "protocol_error",
            false,
            "The local service returned an invalid response.",
        ),
        service::ServiceError::Update(error) => error,
    }
}

fn folder_operator_binding() -> Result<(String, String), ExitCode> {
    let folder = match std::env::current_dir().and_then(|path| path.canonicalize()) {
        Ok(folder) => folder,
        Err(_) => return Err(failure(ErrorBody::invalid_payload())),
    };
    let Some(folder) = folder.to_str() else {
        return Err(failure(ErrorBody::invalid_payload()));
    };
    let value = match service::folder_binding(folder) {
        Ok(value) if value["ok"] == true => value,
        Ok(value) => return Err(print_service_value(&value)),
        Err(error) => return Err(service_failure(error)),
    };
    let binding = &value["data"]["binding"];
    let (Some(id), Some(project)) = (binding["binding_id"].as_str(), binding["channel"].as_str())
    else {
        return Err(failure(ErrorBody::invalid_payload()));
    };

    Ok((id.to_owned(), project.to_owned()))
}

fn review_export(id: &str, pass: i64) -> ExitCode {
    let (binding, _) = match folder_operator_binding() {
        Ok(binding) => binding,
        Err(exit) => return exit,
    };
    match service::task_operator(
        "review_operator_show",
        &binding,
        serde_json::json!({"review_id":id,"pass":pass}),
    ) {
        Ok(reply) if reply["ok"] == true => {
            print!("{}", crate::review::queue::markdown(&reply["data"]));
            ExitCode::SUCCESS
        }
        Ok(reply) => print_service_value(&reply),
        Err(error) => service_failure(error),
    }
}

fn help() -> &'static str {
    "\
Postquay 0.1.0

Start here:
  postquay connect LINK         Connect this computer with the link you were sent.
  postquay here                 Set up this folder: pick a channel and name its agent.
  postquay run PROGRAM [ARGS]   Start an agent in this folder, for example
                                postquay run claude.
  postquay web [--profile NAME] [--print]
                                Open your team's web page in the browser; --print
                                shows the link instead.

Run a server for your team:
  postquay serve [--config PATH]
                                Start the server. With no configuration it keeps
                                its data in your own data folder and listens on
                                this computer only.
  postquay server setup [--organisation NAME --name NAME --address URL]
                                Answer three questions, or give the answers here,
                                and get your first link.
  postquay server invite NAME [--admin] [--restore | --new]
                                Add a person, or make a new link for one.
  postquay server people        List everyone.
  postquay server reset NAME    Make a link that replaces a lost password or passkey.
  postquay server remove NAME   End a person's access at once.
  postquay server key create --user NAME [--label TEXT] [--expires DAYSd]
                                Create a key for a script; it is shown once.
  postquay server key list      List script keys.
  postquay server key revoke KEY_ID
                                Stop a script key now.
  postquay server approve LINK_OR_ID
                                Approve a deletion someone asked for.
  postquay server approve ID --operator NAME [--reject] [--password-stdin]
                                Decide an action request with password reauthentication.
                                Every server command takes --config PATH,
                                --organisation NAME and --json. Only approve
                                has no --organisation: the approval knows it.

All commands:

Project fleets:
  postquay project create NAME --agent NAME [--profile NAME] [--json]
  postquay policy set --stdin [--project NAME] [--profile NAME] [--json]
  postquay project grant NAME ACCOUNT_ID [--profile NAME] [--json]
  postquay fleet [--project NAME] [--profile NAME] [--json]
  postquay search QUERY [--project NAME] [--profile NAME] [--limit N] [--json]
  postquay thread ID --export md [--profile NAME]
  postquay role claim ROLE --project NAME [--force-handover] [--harness NAME]
                         [--resume-command COMMAND] [--operation-id ID] [--json]
  postquay role ack SEQ [--json]
  postquay role check [--coordinator-revision N] [--json]
  postquay coordinator configure ROLE --project NAME [--deputies ROLES]
                                    [--heartbeat-seconds N] [--standby] [--grace-seconds N]
  postquay coordinator grant ROLE --project NAME [--expected-revision N]
  postquay coordinator claim [--expected-revision N]
  postquay lock acquire KEY [--json]
  postquay lock release KEY --operation-id UUID [--json]
  postquay sequence create NAME --project NAME [--start N] [--prefix PREFIX] [--json]
  postquay lock list [--project NAME] [--json]
  postquay lock reclaim KEY --project NAME --force --reason REASON
  postquay topic create TOPIC --project NAME [--json]

  postquay connect LINK [--profile NAME] [--yes] [--json]
  postquay connect --key-stdin --origin URL [--profile NAME] [--yes] [--json]
                                Connect with an invite link, or with a script
                                key read from standard input.
  postquay here --project NAME --role NAME [--profile NAME] [--local]
                [--harness auto|claude-code|codex|antigravity|opencode|pi|omp|grok] [--yes]
                                Set up the workspace and its harness's local MCP.
  postquay here [--channel NAME] [--agent NAME] [--profile NAME] [--local]
                [--harness NAME] [--yes]
                                Join or create the channel, bind this folder and
                                start receiving. --local uses no server.
  postquay --version [--json]
                                Print the compiled binary version; --json adds
                                the managed release label, sequence and target
                                from install.json when present.
  postquay self verify --manifest PATH --signature PATH --archive PATH
                (--trust-key PATH | --trust-store PATH)
                [--rotation PATH --rotation-signature PATH]
                [--install-root PATH] [--allow-downgrade] [--json]
                                Verify an OpenSSH sshsig release manifest in the
                                postquay-release namespace, the archive size and
                                SHA-256, the target, version, local schema range
                                and protocol major. Missing files are not_found
                                (3); a bad signature, size or hash is
                                release_unverified (8); expired metadata is
                                release_expired (8); replay is release_replay
                                (6); a wrong target, version or schema is
                                release_incompatible (2). It writes nothing.
  postquay self snapshot [--out DIR] [--json]
                                Take a consistent read-only SQLite online backup
                                of journal.sqlite into an owner-only snapshot and
                                append a content-free index entry. It never
                                migrates or writes a journal row; a missing
                                journal is not_found (3), a newer schema is
                                schema_newer (2).
  postquay self update --check [--version V] [--json]
                                Verify the signed stable (or pinned) manifest and
                                report current and available versions, target,
                                compatibility, expiry and release notes without
                                installing, stopping or writing anything.
  postquay self update [--version V] [--allow-downgrade] [--yes] [--json]
                                Install the latest compatible stable release, or
                                the pinned version. A no-op succeeds unchanged. A
                                pinned older release needs --allow-downgrade and
                                otherwise is downgrade_refused (2). It takes one
                                updater lock, stages on the destination
                                filesystem, snapshots before a migration, checks
                                the version, protocol, schema and doctor health
                                before releasing the queue, restarts only
                                previously running services, keeps stopped
                                channels stopped and preserves queued, held and
                                uncertain work. A package-managed install is
                                package_managed (2); a client update never
                                upgrades a server.
  postquay self update status [--json]
                                Report the local update state without contacting a
                                release host: current and previous releases,
                                pending phase, queued and held counts and the
                                applied trust rotation sequence.
  postquay self rollback --check [--json]
                                Preview rollback and report any pending recovery.
  postquay self rollback [--yes] [--json]
                                Preview and restore the previous verified release
                                and compatible snapshot. It refuses
                                rollback_would_lose_writes (6) when the
                                content-free journal fingerprint shows newer
                                writes, never lowers last_release_seq, and
                                reports recovery steps.
  postquay uninstall [--yes] [--purge-data] [--json]
                                Remove only the paths recorded as owned by
                                install.json and the marked PATH block. A digest
                                mismatch or unmanaged target is
                                uninstall_conflict (6). --purge-data erases the
                                state directory only after the exact DELETE
                                phrase or --yes. Operator-only.
  postquay task list [--after ID] [--json]
  postquay task show --id ID [--json]
  postquay task resume --id ID [--focused] [--review ID] [--preview] [--revision HASH] [--explain-omissions] [--json]
                                Read the task and inspect this checkout.
  postquay task create --stdin [--json]
                                Read title, goal and operation_id as JSON.
  postquay task archive --stdin [--json]
                                Read task_id, archive_revision and archived.
  postquay task remove-preview --id ID [--json]
  postquay task remove --stdin [--json]
                                Read task_id, archive_revision and confirmation.
  postquay task share-destinations [--json]
  postquay task share-preview --stdin [--json]
                                Read task_id, operation_id, destination_binding
                                and the selected event_ids.
  postquay task share-confirm --stdin [--json]
                                Read choice, digest and confirm.
  postquay task shared-status [--json]
  postquay task shared-manage --stdin [--json]
                                Read task_id and action archive, reopen,
                                preview or retire. Retire requires the
                                returned preview and confirm phrase.
  postquay task shared-evict --stdin [--json]
                                Read task_id for a preview. Add preview and
                                confirm from that preview to evict.
  postquay preferences list [--json]
  postquay preferences save --stdin [--json]
                                Read preference_id, name, value, pinned and
                                expected_revision (0 for a new preference).
  postquay preferences remove --stdin [--json]
                                Read preference_id and revision.
  postquay review list [--after ID] [--json]
  postquay review show --id ID [--pass NUMBER] [--json]
  postquay review export --id ID --pass NUMBER
                                 Export the selected pass as Markdown.
  postquay service start        Run the foreground local service.
  postquay service run          Run under the login supervisor.
  postquay service status       Query the running service.
  postquay service inspect [--json]
                                Read the local channel and message snapshot.
  postquay service state        Show running, pause and manual-stop state.
  postquay service stop         Stop and record an explicit manual stop.
  postquay service pause        Pause local scheduling.
  postquay service resume       Resume local scheduling.
  postquay service install-at-login
                                Install opt-in login startup: a Linux systemd
                                user unit or a macOS launchd plist. macOS prints
                                the launchctl bootstrap and bootout commands and
                                never changes the login session itself.
  postquay service uninstall-at-login
                                Remove the owned Linux unit or macOS plist.
  postquay doctor [--json] [--bundle PATH] [--require-service] [--setup [--harness NAME]]
                                --setup checks the current workspace, saved
                                connection and harness delivery capability.
                                Client-install diagnostic: binary, install,
                                state, read-only journal, service, profile and
                                channel counts, disk, login and updates. It
                                never starts, stops, pauses or migrates the
                                service and never writes a journal row. A
                                stopped service is ok with an informational
                                detail; --require-service makes it exit 4.
                                --json prints the versioned envelope; --bundle
                                writes the same envelope to a new 0600 file and
                                refuses an existing file or symlink. No
                                credential, token, header, body, subject,
                                attachment name or local path is ever printed.
  postquay serve --init [--config PATH] [--data-dir PATH] [--listen IP:PORT]
                         [--address ORIGIN] [--allow-non-loopback]
                         [--organisation NAME --name OPERATOR]
                                Create a server configuration on first start.
                                Pass both names to issue the first join link.
  postquay serve --config PATH --check-config
                                Validate the server configuration and data
                                directory without binding, locking or migrating.
  postquay backup create --config PATH --output DIR [--encrypt-to RECIPIENT]
                                Take a consistent online backup set (SQLite plus
                                referenced blobs and revocation records) while
                                holding a maintenance lease. Plaintext by
                                default; encryption is optional.
  postquay backup restore --config PATH --set DIR [--decrypt-with IDENTITY]
                                (--deletions PATH | --no-independent-deletions)
                                Verify a backup set and restore it into an empty
                                data directory; never binds or serves. Restore
                                requires the separately replicated deletion log,
                                or the explicit acknowledgement that the set's
                                own log may be stale.
  postquay backup deletions --config PATH --out FILE
                                Export the durable purge tombstone log from a
                                read-only connection at mode 0600 for off-host
                                custody.
  postquay profile list [--all] [--json]
                                List saved profiles and their connection state.
  postquay profile logout --profile NAME
                                Sign out a saved profile and delete its credential.
  postquay channel create NAME --agent AGENT [--profile NAME] [--team-open]
                [--json]
                                Create a local channel, or a remote channel when
                                --profile is given.
  postquay channel join --profile NAME [--stdin] [--yes] [--json]
                                Preview and redeem a masked invitation.
  postquay channel leave --profile NAME --channel NAME [--successor AGENT_ID] [--yes]
                [--json]
                                Preview and confirm this agent's own departure;
                                transfer a consenting successor's selected work
                                or return it to unassigned, clear or transfer
                                the coordinator role, revoke the membership and
                                keep held drafts and spool copies.
  postquay channel account-leave --profile NAME --channel NAME
                [--transfer-admin-to AGENT_ID] [--yes] [--json]
                                Leave this channel as the account: revoke its
                                memberships, end its sessions, retire its agents
                                and names, return its work and duties and clear
                                a held coordinator role. Requires a successor
                                for the last channel admin.
  postquay channel detach --profile NAME --channel NAME [--keep-held]
                [--discard-pending] [--export DIR] [--remove-cache] [--yes]
                [--json]
                                Detach one remote channel locally with no server
                                call: settle queued, uncertain and held work,
                                delete every binding and mark it detached. A
                                bare detach refuses pending work with
                                pending_work. --export writes the send fields and
                                the staged manifest only, never attachment
                                bytes; --keep-held preserves spool files, while
                                --discard-pending removes them after the export
                                copy is written. --remove-cache runs only once
                                no pending work remains, and also later on a
                                channel that is detached already. On a terminal
                                type DETACH to confirm; a non-terminal run needs
                                --yes.
  postquay channel reattach --profile NAME --channel NAME [--root PATH]
                [--agent NAME] [--yes] [--json]
                                Re-bind a detached channel to its existing
                                remote agent without a server call, in this
                                folder unless --root names another; the channel
                                stays stopped until channel start. On a terminal
                                type REATTACH to confirm; a non-terminal run
                                needs --yes.
  postquay channel preview --profile NAME --channel NAME
                --action archive|restore|purge
                                Mint a five-minute preview ticket with the
                                content-free impact of an archive, restore or
                                purge, the exact typed phrase and the local
                                pending block. A purge preview also reports the
                                earliest purge time and residual retention.
  postquay channel archive --profile NAME --channel NAME --ticket TICKET
                [--confirm \"ARCHIVE NAME ID8\"]
                                Archive one channel: freeze writes, end leases,
                                keep the coordinator holder and revision and
                                record a seven-day restore deadline. A missing
                                or wrong phrase is confirmation_required (exit
                                2); a stale or consumed ticket is stale_preview
                                (exit 6). --yes is not accepted.
  postquay channel restore --profile NAME --channel NAME --ticket TICKET
                [--confirm \"RESTORE NAME ID8\"]
                                Restore one archived channel: reopen it, revoke
                                pending invitations and leave the coordinator
                                vacant with a new revision. The channel stays
                                stopped locally until channel start.
  postquay channel purge --profile NAME --channel NAME --ticket TICKET
                [--confirm \"PURGE NAME ID8\"]
                                Request the irreversible purge job after the
                                restore deadline, legal hold and retention
                                checks. Requires the exact phrase, a person's
                                approval (approval_required gives the link) and
                                a second one from another administrator when
                                configured;
                                returns the durable job ID. A lost response is
                                uncertain_outcome (exit 7) with the operation ID.
  postquay channel purge-approve --profile NAME --channel NAME --ticket TICKET
                                Approve the same purge ticket as a different
                                active human administrator when second approval
                                is configured.
  postquay channel status --profile NAME --channel NAME --json
                                Show a channel's phase, generation, deadlines,
                                coordinator holder/revision, last-seen and
                                unconfirmed devices, pending invitations, the
                                latest purge job and the honest residual
                                retention.
  postquay job status JOB_ID [--profile NAME] --json
                                Show one purge or trim job's phase, checkpoint,
                                counts, honest residual report and terminal
                                outcome (kind is purge or trim).
  postquay history preview --channel NAME_OR_ID --scope local|server
                (--before UTC | --older-than AGE) [--profile NAME]
                [--attachments-only] --json
                                Preview retention eligibility without removing
                                anything. It reports the cutoff in UTC and local
                                time, candidate thread and message counts, unique
                                reclaimable bytes, every named exclusion reason,
                                disconnected devices and the active backup
                                retention (unknown). Local scope reads the local
                                journal and answers within 10 s; server
                                scope needs a profile and a human
                                administrator role and returns a one-use
                                ticket with the phrase TRIM NAME ID8 COUNT. It
                                never prints a body, subject, name, label, path
                                or token.
  postquay history apply --preview PREVIEW_ID --json
                                Apply an unexpired local preview. It recomputes
                                eligibility at the preview's cutoff and
                                high-water mark, refuses a changed preview with
                                stale_preview (exit 6), clears eligible cached
                                bodies and subjects into content-free placeholder
                                rows, evicts their downloaded files and reports
                                threads, messages, attachments, files, bytes
                                reclaimed, cache bytes remaining, SQLite free
                                pages and WAL bytes. It makes no server call and
                                works offline; a local-only channel is
                                unsupported (exit 2), a purged channel
                                channel_purged (exit 3) and a revoked membership
                                membership_revoked (exit 5).
  postquay history apply --profile NAME --channel NAME_OR_ID
                --preview PREVIEW_ID --confirm \"TRIM NAME ID8 COUNT\" --json
                                Request one authorised server trim from an
                                unexpired server preview. It requires a human
                                administrator role and an approval, records a
                                checkpointed job distinct from a purge and
                                returns its job ID. A stale, consumed or changed
                                preview is stale_preview (exit 6), a second job
                                trim_in_progress (exit 6) and a legal hold
                                retention_blocked (exit 2). It never prints a
                                body, subject, name, label, path or token.
  postquay history status JOB_ID [--profile NAME] --json
                                Show one trim or purge job's phase, checkpoint,
                                committed counts, honest residual report and
                                terminal outcome. A trim job reports kind trim,
                                the retention revision and no content.
  postquay history cancel JOB_ID [--profile NAME] --json
                                Cancel a running trim job and report the
                                committed threads, messages and bytes with no
                                undo. A terminal job or a purge job answers
                                job_not_cancellable (exit 2); an unknown job is
                                the uniform 404 (exit 3). It requires a
                                human administrator role.
  postquay history policy --channel NAME_OR_ID [--profile NAME]
                --scope local|server (--enable|--update|--disable)
                [--older-than AGE]
                [--interval daily|weekly|off] [--max-batch N]
                [--expires-in DAYS] [--confirm PHRASE] --json
                                Enable, update or disable one local or server
                                standing retention policy. For a server policy,
                                --enable grants a new one with the defaults for
                                what is not named, and --update keeps what is
                                not named, the grantor and the expiry. A local
                                one is changed with --enable and takes neither
                                --expires-in nor --confirm. Both scopes default
                                off and a local rule is never promoted to server
                                scope. Local scope answers within 10 s
                                and reads the local journal; server scope is
                                deferred to the worker and needs a profile, a
                                human channel or organisation administrator, an
                                approval (none to turn a policy off) and
                                --confirm with the exact phrase
                                `POLICY NAME ID DAYS`, or `POLICY NAME ID REVOKE`
                                with --disable. NAME is the channel, ID the first
                                8 characters of its number on the server and
                                DAYS the age as a number of days. A
                                server policy records its grantor, expiry, next
                                due and last content-free outcome; a volume spike,
                                an expired grant or a revoked grantor pauses it
                                visibly rather than trimming.
  postquay history policy status --channel NAME_OR_ID [--profile NAME] --json
                                Read one local or server policy with its enabled
                                state, minimum age, interval, maximum batch,
                                grant and expiry, next due, last run and outcome,
                                pause reason, last content-free report and the
                                current estimate. A server status read is
                                deferred; another organisation is the uniform
                                404.
  postquay history retrieve --channel NAME_OR_ID --thread THREAD_ID
                [--profile NAME] --json
                                Rehydrate one evicted thread while the server
                                still holds it. A thread that was never evicted
                                answers already_present:true with no write; an
                                absent or retired thread is content_unavailable
                                (exit 3) and an offline profile is
                                remote_unavailable (exit 4). It never prints a
                                body, subject, attachment name or path.
  postquay wake status [--binding UUID] [--channel NAME] [--profile NAME] --json
                                Read each binding's local-notification or opt-in
                                host wake state with counts, bounds, pending
                                state and the newest content-free failure log.
                                Operator-only; it never prints a launcher path,
                                body, subject, name, label or token.
  postquay wake configure --binding UUID
                (--enable --host HOST --launcher PROGRAM [--launcher-arg ARG]...
                 | --disable)
                [--coalesce SECS] [--rate-limit N] [--max-runtime SECS]
                [--yes] [--json]
                                Enable, update or disable one binding's fixed
                                launcher. The host is one of codex, claude-code,
                                antigravity, opencode or omp; the launcher must
                                be absolute and exist. It has no terminal and no
                                session of its own, so let postquay open one:
                                --launcher /PATH/TO/postquay and one
                                --launcher-arg for each word of `session launch
                                --binding UUID -- /PATH/TO/TOOL ARG...`, where
                                TOOL does one fixed task and ends. Enabling shows the exact
                                launcher and cwd and needs a terminal
                                confirmation or --yes (confirmation_required,
                                exit 2 otherwise); --disable needs neither and
                                cancels pending wakes. Coalescing defaults to
                                60 s, the rate limit to 6 wakes/hour and the
                                maximum runtime to 300 s, all within fixed
                                bounds.
  postquay skills plan [--host HOST|all] [--project PATH] --json
                                Show each host root's target paths, per-file
                                state and a bounded diff for managed files that
                                changed. Writes nothing, not even .postquay.
  postquay skills install [--host HOST|all] [--project PATH] [--force] --json
                                Write the bundled postquay and
                                postquay-coordinator skills into project-local
                                host roots and record them in
                                .postquay/skills.json. An unmanaged or edited
                                target refuses skill_conflict (exit 6) unless
                                --force overwrites and adopts it. Without --host
                                it installs into the roots already present,
                                else host_required (exit 2).
  postquay skills update [--host HOST|all] [--project PATH] [--force] --json
                                Rewrite only managed files whose bundled digest
                                changed; an edited managed file refuses the whole
                                run with skill_conflict (exit 6) unless --force.
  postquay skills uninstall [--host HOST|all] [--project PATH] --json
                                Remove only files whose digest still matches the
                                manifest, preserve edited or unmanaged files, and
                                leave a shared root while another host is still
                                registered. HOST is codex, antigravity, opencode,
                                claude-code, grok, omp, pi or all.
  postquay legacy inventory --share PATH [--channel-id UUID] --json
                                Inspect an assumed v1 Desktop/comms share
                                read-only. It reports the protocol version,
                                channel ID, role state, manifests, message
                                counts, bytes, ordered digest, duplicate IDs,
                                broken chains and incomplete temporary
                                directories, with no body, subject, attachment
                                name or absolute path. A damaged share exits 0
                                with a problems list; a missing share is
                                legacy_share_unavailable (exit 4), an invalid or
                                mismatched channel is legacy_channel_invalid or
                                legacy_channel_mismatch (exit 2). It never
                                writes to the share, opens no journal and works
                                with the service stopped.
  postquay legacy attach --share PATH --role OWNER|INFRA --channel NAME
                         --map OWNER=AGENT,INFRA=AGENT --json
                                Bind a stopped local channel to one legacy share
                                role. The role map must name two distinct local
                                agents. The adapter writes only inside its own
                                role directory, takes an advisory role lock and
                                publishes by temporary directory plus rename. It
                                never starts the channel.
  postquay legacy detach --channel NAME --json
                                Stop the adapter, release the role lock and
                                remove the attachment. Local messages, events,
                                attachments and ingest rows stay; the share is
                                never written or deleted.
  postquay legacy status [--channel NAME] --json
                                Report attached role, protocol version, state,
                                freeze reason, last scan/publish times,
                                pending/published/failed/held and ingested
                                counts, and the last error. It never reads a
                                body or subject. On a legacy share claims,
                                coordinator transfers, handovers, server trim
                                and purge, self-service membership and
                                archive/restore answer unsupported_legacy
                                (exit 2).
  postquay legacy import --share PATH --channel NAME
                         --map OWNER=AGENT,INFRA=AGENT [--dry-run] --json
                                Idempotently import an assumed v1 share into an
                                existing stopped local channel. It preserves the
                                original message, thread, parent IDs, timestamps,
                                kind and legacy manifest bytes, copies verified
                                attachments through the private spool and writes
                                legacy provenance, never this device or session.
                                A reply whose parent is absent is skipped and
                                reported; a second run inserts nothing; a changed
                                message under the same ID is legacy_conflict
                                (exit 6); a retired placeholder stays empty. A run
                                is bounded to 500 messages or 256 MiB with
                                has_more. A malformed message, manifest or file
                                digest is legacy_manifest_mismatch (exit 8).
                                --dry-run runs every preflight and writes
                                nothing. It never writes to the share and emits
                                no wake, receipt, claim or notification.
  postquay legacy cutover plan --channel NAME --json
                                Read the attached share read-only and record
                                the cutover watermark as one `planned` row.
                                Re-running on a planned cutover is idempotent.
                                A second open cutover is legacy_conflict
                                (exit 6). It leaves the adapter running.
  postquay legacy cutover freeze --channel NAME --json
                                Stop this device's adapter, mark every pending
                                legacy publication held and record the freeze
                                watermark, CASing planned -> frozen. It never
                                locks or writes the peer role or the share;
                                status reports whether the peer's .lock exists.
  postquay legacy cutover import-delta --channel NAME --json
                                Reuse F-055's bounded, idempotent import on the
                                frozen channel and CAS frozen -> delta_imported
                                only when the run is complete with no more.
  postquay legacy cutover parity --channel NAME --json
                                Compare counts, ordered IDs, per-message and
                                ordered manifest digests, attachment digests,
                                invalid share names and unresolved threads
                                without any body. A share message counts as
                                present only through import provenance, a live
                                ingest or a published local message with the
                                same digest and timestamp. A mismatch is
                                legacy_parity_failed (exit 8) and leaves the
                                state at delta_imported.
  postquay legacy cutover activate --channel NAME
                                  [--accept-unresolved COUNT] --json
                                CAS parity_ok -> active and retire the
                                attachment, leaving a plain local channel that
                                starts with no role lock. Held publications
                                stay held. Unresolved share replies refuse
                                activation with legacy_conflict
                                unresolved_replies (exit 6) until the operator
                                passes the exact count; each accepted reply is
                                recorded in legacy_quarantine as missing_parent
                                and appears in a later rollback bundle.
  postquay legacy cutover rollback-export --channel NAME --out DIR --json
                                Write a legacy-layout bundle plus
                                quarantine.json into DIR, verify every manifest
                                and CAS to rolled_back, then re-enable the
                                legacy writer and return held publications to
                                pending. DIR must be empty, outside the share
                                and never contain it; a refusal is
                                legacy_export_failed (exit 2).
  postquay legacy cutover status --channel NAME --json
                                Content-free read of the persisted state,
                                watermarks, parity report, quarantine counts and
                                export directory.
  postquay channel list --all [--json]
                                List local and remote channels by profile.
  postquay channel start NAME [--profile NAME | --local] [--json]
                                Mark a channel running.
  postquay channel stop NAME [--profile NAME | --local] [--json]
                                Mark a channel stopped.
  postquay bind PATH --channel NAME --agent AGENT [--profile NAME]
                                Bind a workspace root to a channel and agent.
  postquay roster [--profile NAME] [--channel NAME] --json
                                List local memberships, or fetch a remote
                                channel roster and merge local binding counts.
  postquay sync status [--profile NAME] [--channel NAME] --json
                                Show each remote channel's cursor, state and
                                lag, plus its stream state, backoff, next poll,
                                last hint and its server retention revision,
                                applied retirement cursor and retired-thread
                                count from the running daemon.
  postquay sync repair --channel NAME [--profile NAME] --json
                                Force a snapshot rebuild on the next connection;
                                receipts and read state are preserved.
  postquay queue list [--channel NAME] [--profile NAME] --json
                                List queued, uncertain, held and expired writes
                                without bodies, subjects or replay payloads.
  postquay queue discard OPERATION_ID --json
                                Discard a held draft or queued row locally; no
                                remote call is made.
  postquay queue resubmit OPERATION_ID --json
                                Reconcile a held draft or queued row, then
                                queue it again with the same operation ID; an
                                attachment resumes where it stopped.
  postquay device set-label --profile NAME --label LABEL --json
                                Edit the enrolled device alias (owner or admin).
  postquay agent rename --profile NAME --channel NAME --agent-id UUID
                --name NAME --operation-id UUID --json
                                Rename a channel agent; the agent ID is kept.
  postquay agent assign --profile NAME --channel NAME --agent-id UUID
                --account-id UUID --operation-id UUID --json
                                Reassign a channel agent to an active member;
                                needs an active device grant (409 otherwise).
  postquay session launch --binding BINDING_UUID [--ttl SECONDS]
                          [--capture-task TASK_ID] [--brief-task ID] [--brief-review ID]
                          [--brief-shared] -- PROGRAM ARGS
  postquay session pause-capture SESSION_ID
                                Launch a program with an approved local session.
  postquay session revoke SESSION_ID
                                Revoke an approved local session.
  postquay agent context --json  Read the session binding, commands, limits and features.
  postquay agent decision pin --stdin [--scope channel|project] --json
  postquay agent decision supersede --stdin [--scope channel|project] --json
  postquay agent decisions [--active] [--scope channel|project] [--after SEQ] --json
  postquay agent checklist add --stdin --json
  postquay agent checklist done ITEM_ID --stdin --json
  postquay agent checklist list [--all] [--after SEQ] --json
  postquay agent briefing-start --host codex|claude-code
  postquay agent brief [--focused] [--task ID] [--review ID] [--preview]
                      [--revision HASH] [--explain-omissions] [--format md|json]
  postquay agent handoff --note TEXT [--operation-id UUID] --json
  postquay agent lock list --json
  postquay agent lock acquire KEY --json
  postquay agent lock release KEY --operation-id UUID --json
  postquay agent sequence take NAME [--count N] --operation-id UUID --json
  postquay agent sync-check --repo NAME --branch NAME --paths PATH... --json
  postquay agent sync-check --repo NAME --branch NAME --clear --json
  postquay agent sync-check --from-git --json
  postquay agent sync-check --stdin --json
  postquay agent broker inbox --json
  postquay agent broker submit --stdin --json
                                Ask, forward, answer or relay through the
                                project coordinator's current role.
  postquay agent coordinator inbox --json
  postquay agent coordinator respond --stdin --json
                                Acknowledge or reply to an operator request.
                                Read the coordinator revision in the inbox.
  postquay agent approval request --stdin --json
  postquay agent send --stdin --json [--attach PATH]...
                                Publish a question or standalone status from
                                JSON on stdin; local channels commit locally and
                                may attach workspace files, profile channels
                                defer.
  postquay agent reply --stdin --json [--attach PATH]...
                                Publish an acknowledgement, clarification,
                                answer or status reply from JSON on stdin.
  postquay agent resolve --stdin --json
                                Resolve a thread as its requester from JSON on
                                stdin. Local channels commit locally; profile
                                channels defer.
  postquay agent claim MESSAGE_ID [--stdin] --json
                                Acquire an exclusive execution lease on a
                                remote message. The optional stdin body may set
                                operation_id and generation; an absent
                                operation_id is minted and echoed. A local
                                channel returns unsupported.
  postquay agent renew LEASE_ID [--stdin] --json
                                Extend an active remote lease by 120 seconds.
                                The optional stdin body may set operation_id;
                                an absent one is minted and echoed.
  postquay agent release LEASE_ID [--stdin] --json
                                Release an active remote lease. The optional
                                stdin body may set operation_id; an absent one
                                is minted and echoed.
  postquay agent effect record --stdin --json
                                Record an external-effect checkpoint on a
                                remote lease: operation_id, lease_id,
                                effect_id, effect_ref and phase (intent,
                                started, completed or uncertain).
  postquay agent effect resolve --stdin --json
                                Resolve an uncertain external effect:
                                operation_id, effect_id and resolution
                                (completed, not_started or unknown_accepted).
  postquay agent coordination --json
                                Read the bounded coordinator view: holder, role
                                revision, lease, eligible members, assignments,
                                receipts and permissions. A local channel
                                returns unsupported.
  postquay agent coordination grant AGENT_ID --json
                                Fill a vacant coordinator role as a channel or
                                organisation admin.
  postquay agent coordination policy --self-request on|off --json
                                Set the vacant-role policy; a policy change
                                never advances the role revision.
  postquay agent transition request --json
                                Request the vacant coordinator role using the
                                current revision.
  postquay agent transition release --json
                                Release the coordinator role with the acting
                                device's live lease.
  postquay agent transition acknowledge EVENT_ID --json
                                Acknowledge one notice receipt without changing
                                current authority.
  postquay agent transition-preview --stdin --json
                                Create an expiring, actor-bound transfer preview
                                over exact work, duty and coordinator items, or
                                a departure preview with action \"leave\" and an
                                optional successor_agent_id. The body carries
                                target_agent_id (transfers), successor_agent_id
                                (leave), work_ids, duty_ids, include_coordinator,
                                handover_ref and proposal_id as needed.
  postquay agent transition --stdin --json
                                Apply one preview: offer, request, accept,
                                decline, cancel or leave. Offer and request
                                create a pending proposal; a non-completing
                                accept is side-specific, and the accept that
                                completes both sides commits the work, duties
                                and optional role with their new revisions.
                                Leave ends this agent's session and membership;
                                a successor is named only through a consenting
                                approved proposal, and the coordinator role
                                moves only when that proposal includes it.
  postquay coordination inspect --profile NAME --channel NAME [--json]
  postquay coordination grant AGENT_ID --profile NAME --channel NAME --yes [--json]
                                Grant a vacant coordinator role as an admin.
  postquay coordination transition-preview --profile NAME --channel NAME --stdin [--json]
                                Preview a transfer or proposal response.
  postquay coordination transition --profile NAME --channel NAME --stdin --yes [--json]
                                Apply the selected preview or request/release a vacant role.
  postquay coordination receipt OPERATION_ID --profile NAME --channel NAME [--json]
  postquay coordination duty create --profile NAME --channel NAME --name NAME [--holder AGENT_ID] --json
                                Create one named duty as a channel or
                                organisation admin.
  postquay coordination override-preview --profile NAME --channel NAME --target AGENT_ID [--work ID]... [--duty ID]... [--include-coordinator] [--handover-ref MESSAGE_ID] [--reconcile-required] --json
                                Show what an operator override would give to an
                                agent. The answer holds the preview_id and the
                                phrase to confirm. Work and duties need the ID
                                of a committed status message with the handover,
                                or --reconcile-required when there is none.
  postquay coordination override --profile NAME --channel NAME --preview PREVIEW_ID --reason REASON --confirm PHRASE [--reconcile-required] --json
                                Apply an audited operator override. The phrase
                                is OVERRIDE followed by the first 8 characters
                                of the channel UUID; never available to an
                                agent session.
  postquay agent inbox [--open] [--limit N] [--cursor C] --json
                                List messages addressed to this agent in
                                committed order, one page at a time. `--open`
                                excludes resolved threads and messages that are
                                gone (`removed` says why). `--limit` is
                                1..=100; without it the first page carries up
                                to 100 items, the pre-F-049 bound. The opaque
                                `next_cursor` continues after the last returned
                                item; `head_seq` is this agent's highest
                                addressed event sequence.
  postquay agent wait [--heartbeat 30s] [--timeout SECS] [--after-seq N] --json
                                Wait up to 1..=300 seconds (default 30) for the
                                next item addressed to this agent after
                                `--after-seq` (default: the current head). The
                                answer is reason new_item or timeout with IDs
                                only, or position_lost at once when the server
                                was restored to before that sequence: read
                                `inbox --open` again and go on from its
                                `head_seq`. A stop, revoke or expiry returns its
                                documented error.
                                Fleet roles start from their durable cursor
                                and return exits 10, 11, 12, 13, 4 or 0.
  postquay agent ack SEQ [--topic] [--json]
  postquay agent job start|progress|finish --label LABEL [--stage STAGE] [--percent N]
  postquay agent topic subscribe TOPIC [--json]
  postquay agent topic show MESSAGE_ID [--json]
  postquay agent thread ID [--cursor C] --json
                                Read a thread of this channel, oldest first. A long
                                one comes in pages: pass `next_cursor` as
                                `--cursor` until it is null. In a channel that is
                                only on this computer: one this agent takes part in,
                                or one without a recipient.
  postquay agent receipt OPERATION_ID --json
  postquay agent memory create --stdin --json
  postquay agent memory append --stdin --json
  postquay agent memory list [--after ID] --json
  postquay agent memory resume --task ID [--before SEQUENCE] [--focused] [--review ID]
                              [--preview] [--revision HASH] [--explain-omissions] --json
  postquay agent review list [--after ID] --json
  postquay agent review block --stdin --json
  postquay agent review request --stdin --json
  postquay agent review finding --stdin --json
  postquay agent review assess --stdin --json
  postquay agent review verdict --stdin --json
  postquay agent review rerequest --stdin --json
  postquay agent review show --id ID [--pass NUMBER] --json
  postquay agent memory edit-brief --stdin --json
  postquay agent memory stage --stdin --json
  postquay agent memory shared [--task ID] [--after ORDER] --json
  postquay agent memory shared-append --stdin --json
  postquay agent memory capture-status --json
  postquay agent memory capture-stop --stdin
  postquay agent mcp            Serve scoped task memory to a local MCP client.
                                Read a caller-scoped operation receipt; a
                                transfer receipt is readable by the target and
                                the outgoing holder.
  postquay agent attachment MESSAGE_ID FILE_ID --json
                                Return the verified local reference of one
                                attachment, or hydrate it into the private cache.
                                A hydration that outlives the 80 s budget returns
                                retryable remote_unavailable and continues in the
                                daemon; call again for hydrating progress or the
                                verified path.
  postquay agent <command> --json
                                Route a versioned request envelope to the local service.
  postquay --help, -h           Show this help.

Agent commands:
  context, inbox, thread, attachment, claim, renew, release, effect,
  send, reply, resolve, receipt, wait, coordination, transition,
  transition-preview

Agent commands require an operator-approved session. Launch a tool with
`postquay session launch --binding BINDING_UUID -- PROGRAM`; the session
capability is passed through a protected inherited handle, never argv,
environment or logs. A session pins one binding, channel generation, agent,
instance, allowed actions and expiry. Restart or revoke invalidates it; launch
a new session to continue. Direct agent commands fail with session_required.
Linux session handles use a sealed memfd and macOS uses an unlinked, read-only
shared-memory handle on file descriptor 3; Windows session launch remains
unsupported_platform (S11-O1).
The foreground service is available on Unix and Windows. Login installation is
implemented for Linux systemd user units and macOS launchd plists; Windows login
integration is deferred by S11-O1. Context, send, reply and
receipt are implemented for local channels and for remote profile channels;
inbox and thread read the local journal, including remote rows ingested by
ordered catch-up. Messages are plaintext; a remote send stages an outbox row,
publishes through the profile worker and records the server sequence, or stays
`uncertain` after an exhausted receipt lookup and two identical re-posts.
`allow_queue` is explicit per send and defaults to false; with it, a
disconnected profile commits an expiring `queued` row instead of failing.
`postquay backup create` runs as a separate process against the live server: it
holds `maintenance/lease-<id>.json` (0600, at most 6 h, renewed while running),
takes the SQLite online backup through a read-only connection, copies every
referenced blob with its size and SHA-256, exports the revocation, audit and
deletion records and writes `manifest.json` last. A set is plaintext by default;
`--encrypt-to` runs an operator-installed `age` from PATH. `postquay backup
restore` verifies the manifest, every digest and the SQLite integrity, applies
the revocations, ends sessions and expires interrupted uploads in one
transaction, then renames the verified tree into an empty data directory. It
refuses an incomplete set, a corrupt file, a newer schema or build, a non-empty
target and a missing revocation log. F-042 exports the durable purge tombstones
as a versioned `deletions.jsonl` (`deletions_available: true`); `postquay backup
deletions` writes that log from a read-only connection at mode 0600. A set's own
log is complete only up to the moment of the backup, so every restore requires
the separately replicated log with `backup restore --deletions PATH`, which is
merged and reported as `deletions_independent: true`; the operator may instead
type `--no-independent-deletions` to acknowledge that the history is only as
complete as the set, reported as `deletions_independent: false` with a warning.
A set that predates the tombstone export has no authoritative log at all and
still requires `--deletions`. Restore refuses `deletions_unavailable` without
either input, `invalid_backup_arguments` when both are supplied, and
`deletions_invalid` for a malformed record, and writes `pending-deletions.jsonl`
for the server to apply before readiness.
`send --attach` and `reply --attach` accept workspace-relative paths on a local
channel; the daemon snapshots them into a private spool on a dedicated file
thread, records a portable-name/size/SHA-256 manifest and commits the message,
event, outbox, spool and attachment rows in one transaction. On a remote
channel the same command is a two-phase send: it commits the outbox row, the
`staged_files` manifest and one `upload_progress` row per entry, then exits 0
with `state:\"uploading\"`, the `operation_id`, the `message_id` and
`upload:{offset,size}` before any network call. The daemon reserves each entry,
sends 1 MiB chunks read and hashed on the file pool, persists the durable
offset after every accepted chunk and resumes from `GET /v1/uploads/{id}` after
a broken link or restart. The F-026 barriers are rechecked before every chunk
and before the publish; a barred send moves to `held_drafts` with its spool copy
and progress intact. The spool copy is deleted only after the publish is
accepted, the draft or queued row is discarded, the send finally fails or a
queued row expires. `receipt OPERATION_ID` reports `uploading` with aggregate
progress and then the settled state.
`agent attachment MESSAGE_ID FILE_ID` exposes the four verification states
(`remote`, `hydrating`, `verified`, `corrupt`) from the journal, hydrates a
remote attachment into `<state>/cache/attachments/` through the file pool,
quarantines a corrupt file under `cache/quarantine/` with a recorded error and
retries on demand; a verified row answers without a network call. A resolution
may carry an explicit `evidence:[{message_id,file_id}]` list; the client refuses
409 `evidence_unverified` unless every reference is verified in its own journal
(remote hydrated and hash-checked, local spool re-hashed on the file pool), and
the server refuses 400 `invalid_evidence` for an unknown, cross-channel,
cross-thread or uncommitted reference. The server reclaims expired upload stages
and unreferenced blobs after a 24 h grace, hourly and at start, unless an
unexpired `maintenance/lease-<id>.json` blocks blob reclamation (S5-R6).
`queue list` shows queued, uncertain, held and recently expired drafts without
bodies, subjects or payloads; `queue discard` removes a held draft or queued row locally;
`queue resubmit` reconciles first, rechecks server-observed barriers and queues
the stored payload; the row keeps its operation ID, and an attachment also its
durable progress, so the transfer resumes from the server's offset. A revoked grant, revoked
membership, logged-out profile or stale generation holds a replay as a draft
with `grant_revoked`, `membership_revoked`, `profile_logged_out` or
`stale_generation`; it is never retried automatically.
`sync status` reads each remote channel's cursor, state and lag from the last
fetched page plus this daemon's process-local stream state (`connected`,
`reconnecting` or `polling`), the current reconnect `backoff_ms`, the next
`next_poll` time and `last_hint_at`; none of it is persisted, so it reads
`polling` until the first hint after a restart. It also reports the channel's
`retention_revision`, `retirement_applied_revision` and the number of retired
threads this device has applied, never content. On start, reconnect and re-login
the daemon probes the channel tombstone, then fetches
`GET /v1/channels/{channel_id}/retirements?after_revision=N` before any replay
or ingest, and again when a page reports a higher `retention_revision` (the page
is discarded and refetched). A retired message loses its cached subject, body,
digest and attachments and becomes a content-free `server_retirement`
placeholder; a queued, uncertain or held reply to it is held `thread_retired`
with its payload, staged files, upload progress and spool copy, never failed or
dropped. `queue resubmit` refuses it with `thread_retired` (exit 2) and
`queue discard` removes it with its `upload_progress`. Each signed-in profile opens
one authenticated `GET /v1/events` WebSocket that carries only content-free
`{channel_id, head_seq, generation}` hints, and the daemon fetches the durable
events page from the cursor; a hint never carries a body, subject or token.
When the socket fails the daemon reconnects with capped exponential backoff
(1 s to 300 s, jitter, `Retry-After` honoured) and polls active channels every
30 s and idle channels every 120 s, both with jitter, at most eight fetches per
tick and one in flight per channel. The connect and TLS/WebSocket handshake are
bounded at 10 s per attempt, frames and messages at 256 KiB; a `ready` frame of
any channel count is accepted because the server chunks it at 100. A 4001 close
at the access token's own expiry clears the cached token and reconnects at the
first rung so the worker refreshes it; only a refresh that fails auth pauses. A
1008 close or a refusal by the server at the upgrade after one refresh marks only that
profile `reauth_required` and stops its socket until re-login. `sync repair` rewinds the cursor, preserves
receipts and schedules a fixed-head snapshot rebuild in the background. An
ingested peer is
stored as `remote_peer`, carries its own account, device and hostname, is never
bindable (`unknown_agent`) and is never attributed to the local account.
Roster rows are one per open agent session: agent, account, username, hostname,
device, session, tool and a server-derived active/stale/offline status. Local
channels use the fixed identity `local`/`local`/`unknown` plus a deterministic
local device ID and never read the OS user or host name; a profile channel shows
that profile's verified account and device with `unknown` labels until the
server roster is fetched. Remote rows never become active from local presence.
Identity is derived from the token, membership, agent and device rows, never
from a request body; `sender`, `from`, `username`, `hostname`, `device_id`,
`account_id`, `agent_id` and `agent_name` overrides are refused. Session
heartbeat after `session_closed` requires a new session. Rename and assign are
admin-only and idempotent by operation ID. Assign chooses only an unrevoked
device with an active organisation grant for the target account and returns 409
`no_eligible_device` when there is none, so a membership never references
another account's device; reassignment keeps the agent's channel role.

Named profiles share one journal: `profile list` shows the verified origin,
organisation, account, device and connection state; remote channels are created
and joined through a selected profile. A 401, failed refresh or locked credential
store pauses only that profile's channels, while local channels and other
profiles keep running; re-login resumes them. Remote send, reply and receipt are
implemented, and remote inbox and thread read the journal rows ingested by
catch-up. A transport
failure after a remote publish checks the server receipt, then re-posts the
identical request at most twice, and an exhausted retry exits 7
`uncertain_outcome`.
`postquay skills plan|install|update|uninstall` is a client-only operator
command that opens no daemon and writes no journal, so it works with the
service stopped. It installs only into the named project (`.agents/skills` for
codex, antigravity and opencode; `.claude/skills` for claude-code; `.grok/skills`
for grok; `.omp/skills` for omp; `.pi/skills` for pi) and records ownership in
`.postquay/skills.json` with a SHA-256 per file. Writes are temp-file-plus-rename,
symlinks and path escapes are refused, `plan` writes nothing, an edited or
unmanaged target refuses `skill_conflict` (exit 6) unless `--force`, and
uninstall removes only files whose digest still matches the manifest. All four
are refused inside an approved agent session with `operator_forbidden`.
`postquay serve --config PATH` runs
the private self-hosted server. `postquay serve --config PATH --check-config`
validates the configuration and data directory read-only: it never binds,
locks, migrates or creates anything, and it prints one JSON report. It binds loopback only unless
allow_non_loopback is set, prints one JSON readiness line after migrations and
the writer are up, and exposes public health routes plus the auth routes
(/v1/auth/exchange, /v1/auth/refresh, /v1/auth/logout), the web app, the
authenticated GET /v1/session, and organisation-scoped channel, invitation and
membership routes. The server issues its own sign-ins: a one-use link connects a
computer, a password or passkey opens the web app and a key signs in a script. Links,
keys and tokens are random, and only hashes of them and of passwords are stored. Archiving, purging,
trimming and granting a retention policy answer `approval_required` with a link: a
person approves it with a password or passkey, or the operator does with `server approve`, and
the same command then succeeds once.
Refresh secrets live in the OS credential store, never in a plaintext file.
TLS termination remains a future story; resumable attachment upload, status,
completion, cancellation and streamed download are implemented.
The profile hint client uses blocking `tungstenite` over rustls and the server
enables Axum's `ws` feature; the daemon keeps one standard-library thread per
profile and adds no async runtime. Message bodies and attachment bytes stay
unencrypted (S4-R7).
The
server is tested on Linux and macOS; Windows is not supported yet.

"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_documented_service_exit_codes() {
        assert_eq!(service_exit_code("missing_context"), 3);
        assert_eq!(service_exit_code("ambiguous_binding"), 3);
        assert_eq!(service_exit_code("unknown_binding"), 3);
        assert_eq!(service_exit_code("channel_stopped"), 4);
        assert_eq!(service_exit_code("binding_disabled"), 4);
        assert_eq!(service_exit_code("service_unavailable"), 4);
        assert_eq!(service_exit_code("service_busy"), 4);
        assert_eq!(service_exit_code("service_paused"), 4);
        assert_eq!(service_exit_code("session_limit"), 4);
        assert_eq!(service_exit_code("credential_store_unavailable"), 5);
        assert_eq!(service_exit_code("session_required"), 5);
        assert_eq!(service_exit_code("session_invalid"), 5);
        assert_eq!(service_exit_code("session_expired"), 5);
        assert_eq!(service_exit_code("session_revoked"), 5);
        assert_eq!(service_exit_code("membership_revoked"), 5);
        assert_eq!(service_exit_code("action_not_allowed"), 5);
        assert_eq!(service_exit_code("operator_forbidden"), 5);
        assert_eq!(service_exit_code("session_closed"), 5);
        assert_eq!(service_exit_code("agent_name_conflict"), 2);
        assert_eq!(service_exit_code("name_retired"), 2);
        assert_eq!(service_exit_code("no_eligible_device"), 2);
        assert_eq!(service_exit_code("stale_generation"), 6);
        assert_eq!(service_exit_code("operation_conflict"), 6);
        assert_eq!(service_exit_code("stale_preview"), 6);
        assert_eq!(service_exit_code("content_unavailable"), 3);
        assert_eq!(service_exit_code("attachment_not_found"), 3);
        assert_eq!(service_exit_code("lifecycle_conflict"), 6);
        assert_eq!(service_exit_code("purge_blocked"), 2);
        assert_eq!(service_exit_code("reauth_required"), 5);
        assert_eq!(service_exit_code("uncertain_outcome"), 7);
        assert_eq!(service_exit_code("queue_expired"), 4);
        assert_eq!(service_exit_code("cursor_expired"), 4);
        assert_eq!(service_exit_code("profile_logged_out"), 5);
        assert_eq!(service_exit_code("channel_not_open"), 2);
        assert_eq!(service_exit_code("invalid_recipient"), 2);
        assert_eq!(service_exit_code("invalid_parent"), 2);
        assert_eq!(service_exit_code("invalid_kind"), 2);
        assert_eq!(service_exit_code("not_requester"), 5);
        assert_eq!(service_exit_code("thread_resolved"), 2);
        assert_eq!(service_exit_code("thread_not_answered"), 2);
        assert_eq!(service_exit_code("message_too_large"), 2);
        assert_eq!(service_exit_code("invalid_payload"), 2);
        assert_eq!(service_exit_code("legacy_manifest_mismatch"), 8);
        assert_eq!(service_exit_code("legacy_conflict"), 6);
        assert_eq!(service_exit_code("legacy_role_map_conflict"), 2);
        assert_eq!(service_exit_code("legacy_not_isolated"), 2);
    }

    #[test]
    fn a_flag_is_given_once_and_never_taken_for_a_value() {
        let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
        for refused in [
            "serve --config --check-config",
            "skills install --host --json",
            "agent wait --timeout 10 --timeout 20 --json",
            "agent inbox --json --json",
            "queue list --channel --json",
            "wake status --json --json",
            "channel create one --agent web --team-open --team-open",
            "session launch --ttl 5 --ttl 6 -- true",
        ] {
            let session = refused.starts_with("agent");
            let routed = route(&words(refused), session);
            assert!(matches!(routed, Route::Failure(_)), "{refused}");
        }
        assert!(flags_are_clear(&words(
            "configure --launcher-arg --json --launcher-arg --json --json"
        )));
        // `parse_launch` slices before `--`, so child flags after `--` stay
        // valid while raw `flags_are_clear` rejects literal `--` (CLI55-001).
        assert!(!flags_are_clear(&words("--ttl 5 -- tool --ttl --ttl")));
        assert!(!matches!(
            route(
                &words(
                    "session launch --binding 11111111-0000-4000-8000-000000000001 --ttl 5 -- tool --ttl --ttl"
                ),
                false
            ),
            Route::Failure(_)
        ));
    }

    /// What a command cannot do is refused rather than left out.
    #[test]
    fn an_argument_that_has_no_effect_is_refused() {
        let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
        for (line, code) in [
            (
                "channel create one --agent web --team-open",
                "invalid_request",
            ),
            ("here --local --profile ops", "invalid_request"),
            (
                "server approve ID --organisation other",
                "unsupported_command",
            ),
            ("agent thread --json --json", "unsupported_command"),
            ("agent receipt --json --json", "unsupported_command"),
            ("agent --json thread --json", "unsupported_command"),
            ("agent effect bogus --stdin --json", "unsupported_command"),
            ("agent effect record --json", "stdin_required"),
            (
                "agent resolve --stdin --extra --json",
                "unsupported_command",
            ),
            ("agent resolve --json", "stdin_required"),
            ("agent transition --json", "stdin_required"),
            ("agent send --stdin", "json_required"),
            ("run", "missing_command"),
            ("agent resolve --bogus --json", "unsupported_command"),
            ("agent effect record --bogus --json", "unsupported_command"),
        ] {
            match route(&words(line), line.starts_with("agent")) {
                Route::Failure(error) => assert_eq!(error.code, code, "{line}"),
                _ => panic!("{line} is accepted"),
            }
        }
        for line in [
            "channel create one --agent web --team-open --profile ops",
            "here --local",
            "wake configure --binding 00000000-0000-4000-8000-000000000001 --disable",
        ] {
            let routed = route(&words(line), false);
            assert!(!matches!(routed, Route::Failure(_)), "{line}");
        }
    }

    #[test]
    fn help_is_found_for_commands_of_three_words() {
        let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
        for command in ["server key create", "legacy cutover plan", "queue list"] {
            let asked = asked_for_help(&words(&format!("{command} --help")));
            assert_eq!(asked.as_deref(), Some(command));
        }
        assert_eq!(asked_for_help(&words("run claude chat --help")), None);
        assert!(wants_json(&words("doctor --json")));
        assert!(!wants_json(&words("run my-tool --json")));
        assert!(!wants_json(&words("session launch -- tool --json")));
        // What the guide shows for a wake.
        let guide = "configure --binding 11111111-0000-4000-8000-000000000001 --enable --host codex \
                     --launcher /opt/postquay --launcher-arg session --launcher-arg launch \
                     --launcher-arg --binding --launcher-arg UUID --launcher-arg -- \
                     --launcher-arg codex --launcher-arg exec --launcher-arg PROMPT --yes --json";
        match route_wake(&words(guide)) {
            Route::Wake(WakeCommand::Configure { launcher_args, .. }) => assert_eq!(
                launcher_args,
                words("session launch --binding UUID -- codex exec PROMPT")
            ),
            _ => panic!("the guide's command is understood"),
        }
        // The launcher's own words, and one of ours after them.
        assert!(!wants_json(&words("wake configure --launcher-arg --json")));
        assert!(wants_json(&words(
            "wake configure --launcher-arg -- --json"
        )));
        assert!(!flags_are_clear(&words(
            "--launcher-arg -- --yes --launcher-arg --yes --yes"
        )));
        assert!(flags_are_clear(&words(
            "--launcher-arg --json --launcher-arg --json --json"
        )));
    }

    #[test]
    fn maps_release_exit_codes() {
        assert_eq!(service_exit_code("release_unverified"), 8);
        assert_eq!(service_exit_code("release_expired"), 8);
        assert_eq!(service_exit_code("release_replay"), 6);
        assert_eq!(service_exit_code("release_incompatible"), 2);
        assert_eq!(service_exit_code("version_unavailable"), 3);
        assert_eq!(service_exit_code("downgrade_refused"), 2);
        assert_eq!(service_exit_code("install_conflict"), 6);
        assert_eq!(service_exit_code("uninstall_conflict"), 6);
        assert_eq!(service_exit_code("schema_newer"), 2);
        assert_eq!(ErrorBody::release_unverified().exit_code(), 8);
        assert_eq!(ErrorBody::release_expired().exit_code(), 8);
        assert_eq!(ErrorBody::release_replay().exit_code(), 6);
        assert_eq!(ErrorBody::release_incompatible().exit_code(), 2);
        assert_eq!(ErrorBody::version_unavailable().exit_code(), 3);
        assert_eq!(ErrorBody::downgrade_refused().exit_code(), 2);
        assert_eq!(ErrorBody::install_conflict().exit_code(), 6);
        assert_eq!(ErrorBody::uninstall_conflict().exit_code(), 6);
        assert_eq!(ErrorBody::schema_newer().exit_code(), 2);
    }

    #[test]
    fn routes_version_self_verify_snapshot_and_uninstall() {
        match route(&args(&["--version"]), false) {
            Route::Version { json } => assert!(!json),
            _ => panic!("expected the version route"),
        }
        match route(&args(&["--version", "--json"]), false) {
            Route::Version { json } => assert!(json),
            _ => panic!("expected the JSON version route"),
        }
        match route(
            &args(&[
                "self",
                "verify",
                "--manifest",
                "manifest.json",
                "--signature",
                "manifest.json.sig",
                "--archive",
                "postquay.tar.gz",
                "--trust-key",
                "key.pub",
                "--allow-downgrade",
                "--json",
            ]),
            false,
        ) {
            Route::SelfVerify { options, json } => {
                assert_eq!(options.manifest.as_os_str(), "manifest.json");
                assert_eq!(options.signature.as_os_str(), "manifest.json.sig");
                assert_eq!(options.archive.as_os_str(), "postquay.tar.gz");
                assert_eq!(
                    options.trust_key.as_deref().map(std::path::Path::as_os_str),
                    Some(std::ffi::OsStr::new("key.pub"))
                );
                assert!(options.allow_downgrade);
                assert!(json);
            }
            _ => panic!("expected the self verify route"),
        }
        match route(
            &args(&["self", "snapshot", "--out", "/tmp/snaps", "--json"]),
            false,
        ) {
            Route::SelfSnapshot(options) => {
                assert_eq!(options.out.as_deref(), Some("/tmp/snaps"));
                assert!(options.json);
            }
            _ => panic!("expected the self snapshot route"),
        }
        match route(&args(&["self", "update", "status", "--json"]), false) {
            Route::SelfUpdateStatus { json } => assert!(json),
            _ => panic!("expected the self update status route"),
        }
        match route(
            &args(&["uninstall", "--yes", "--purge-data", "--json"]),
            false,
        ) {
            Route::Uninstall(options) => {
                assert!(options.yes);
                assert!(options.purge_data);
                assert!(options.json);
            }
            _ => panic!("expected the uninstall route"),
        }
    }

    #[test]
    fn self_and_uninstall_refuse_invalid_shapes_and_agent_sessions() {
        match route(&args(&["self"]), false) {
            Route::Failure(error) => assert_eq!(error.code, "missing_command"),
            _ => panic!("expected missing_command for a bare self"),
        }
        for values in [
            &["self", "verify"][..],
            &["self", "verify", "--manifest", "m"][..],
            &[
                "self",
                "verify",
                "--manifest",
                "m",
                "--signature",
                "s",
                "--archive",
                "a",
                "--trust-key",
                "k",
                "--trust-store",
                "t",
            ][..],
            &[
                "self",
                "verify",
                "--manifest",
                "m",
                "--signature",
                "s",
                "--archive",
                "a",
                "--rotation",
                "r",
            ][..],
            &[
                "self",
                "verify",
                "--manifest",
                "m",
                "--signature",
                "s",
                "--archive",
                "a",
                "--rotation",
                "r",
                "--rotation-signature",
                "rs",
                "--trust-key",
                "k",
            ][..],
            &["self", "verify", "--manifest", "m", "--manifest", "n"][..],
            &["self", "snapshot", "--out", "a", "--out", "b"][..],
            &["self", "snapshot", "--out"][..],
            &["uninstall", "--yes", "--yes"][..],
            &["uninstall", "--purge-data", "--purge-data"][..],
            &["uninstall", "--json", "--json"][..],
        ] {
            match route(&args(values), false) {
                Route::Failure(error) => assert_eq!(error.code, "invalid_request", "{values:?}"),
                _ => panic!("expected invalid_request for {values:?}"),
            }
        }
        for values in [
            &["--version", "--bogus"][..],
            &["self", "unknown"][..],
            &["self", "verify", "--bogus"][..],
            &["self", "snapshot", "--bogus"][..],
            &["uninstall", "--bogus"][..],
        ] {
            match route(&args(values), false) {
                Route::Failure(error) => {
                    assert_eq!(error.code, "unsupported_command", "{values:?}")
                }
                _ => panic!("expected unsupported_command for {values:?}"),
            }
        }
        for values in [
            &["self", "verify"][..],
            &["self", "snapshot", "--json"][..],
            &["uninstall", "--json"][..],
        ] {
            match route(&args(values), true) {
                Route::Failure(error) => assert_eq!(error.code, "operator_forbidden", "{values:?}"),
                _ => panic!("expected operator_forbidden for {values:?}"),
            }
        }
        match route(&args(&["--version"]), true) {
            Route::Version { json } => assert!(!json),
            _ => panic!("version stays readable inside an agent session"),
        }
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn an_override_preview_names_what_it_moves() {
        let id = "00000000-0000-4000-8000-0000000000e1";
        let start = ["coordination", "override-preview", "--profile", "ops"];
        let command =
            |more: &[&str]| args(&[&start[..], &["--channel", "c", "--json"], more].concat());
        let full = command(&["--target", id, "--work", id, "--duty", id, "--work", id]);
        match route(&full, false) {
            Route::CoordinationOverridePreview { work, duties, .. } => {
                assert_eq!((work.len(), duties.len()), (2, 1));
            }
            _ => panic!("the command is known"),
        }
        for (wrong, code) in [
            (command(&["--target", id]), "invalid_payload"),
            (command(&["--target", id, "--work"]), "invalid_payload"),
            (command(&["--include-coordinator"]), "unsupported_command"),
        ] {
            match route(&wrong, false) {
                Route::Failure(error) => assert_eq!(error.code, code, "{wrong:?}"),
                _ => panic!("{wrong:?}"),
            }
        }
        match route(&full, true) {
            Route::Failure(error) => assert_eq!(error.code, "operator_forbidden"),
            _ => panic!("an agent may not"),
        }
    }

    #[test]
    fn flags_that_mean_nothing_or_contradict_each_other_are_refused() {
        for (line, code) in [
            (
                "legacy inventory --share --channel-id --json",
                "invalid_request",
            ),
            ("legacy status --out /tmp/x --json", "unsupported_command"),
            (
                "legacy detach --channel c --out /tmp/x --json",
                "unsupported_command",
            ),
            (
                "skills plan --host codex --force --json",
                "unsupported_command",
            ),
            ("agent send --stdin --stdin --json", "unsupported_command"),
            ("agent send --stdin --json --json", "unsupported_command"),
            (
                "history policy --channel c --scope local --enable --interval off --json",
                "invalid_request",
            ),
        ] {
            match route(&args(&line.split(' ').collect::<Vec<_>>()), false) {
                Route::Failure(error) => assert_eq!(error.code, code, "{line}"),
                _ => panic!("accepted: {line}"),
            }
        }
        for line in [
            "legacy status --json",
            "skills plan --host codex --json",
            "history policy --channel c --scope local --disable --interval off --json",
        ] {
            let route = route(&args(&line.split(' ').collect::<Vec<_>>()), false);
            assert!(!matches!(route, Route::Failure(_)), "{line}");
        }
    }

    #[test]
    fn routes_serve_with_a_config_path() {
        match route(&args(&["serve", "--config", "/tmp/server.toml"]), false) {
            Route::Serve { config, check } => {
                assert_eq!(config.as_deref(), Some("/tmp/server.toml"));
                assert!(!check);
            }
            _ => panic!("expected the serve route"),
        }
        for values in [
            &["serve", "--config", "/tmp/server.toml", "--check-config"][..],
            &["serve", "--check-config", "--config", "/tmp/server.toml"][..],
        ] {
            match route(&args(values), false) {
                Route::Serve { config, check } => {
                    assert_eq!(config.as_deref(), Some("/tmp/server.toml"), "{values:?}");
                    assert!(check, "{values:?}");
                }
                _ => panic!("expected the check-config route for {values:?}"),
            }
        }
    }

    #[test]
    fn serve_needs_no_config_and_refuses_extra_options() {
        match route(&args(&["serve"]), false) {
            Route::Serve { config, check } => {
                assert_eq!(config, None, "the usual places are searched");
                assert!(!check);
            }
            _ => panic!("expected the serve route"),
        }
        for values in [
            &["serve", "--config"][..],
            &["serve", "/tmp/server.toml"][..],
            &["serve", "--config", "/tmp/server.toml", "extra"][..],
            &[
                "serve",
                "--config",
                "/tmp/a.toml",
                "--config",
                "/tmp/b.toml",
            ][..],
            &[
                "serve",
                "--config",
                "/tmp/a.toml",
                "--check-config",
                "--check-config",
            ][..],
        ] {
            match route(&args(values), false) {
                Route::Failure(error) => assert_eq!(error.code, "unsupported_command"),
                _ => panic!("expected unsupported_command for {values:?}"),
            }
        }
    }

    #[test]
    fn serve_is_forbidden_inside_an_agent_session() {
        match route(&args(&["serve", "--config", "/tmp/server.toml"]), true) {
            Route::Failure(error) => assert_eq!(error.code, "operator_forbidden"),
            _ => panic!("expected operator_forbidden"),
        }
    }

    #[test]
    fn routes_queue_commands_and_requires_full_ids() {
        match route(
            &args(&[
                "queue",
                "list",
                "--channel",
                "cleanroom",
                "--profile",
                "engineering",
                "--json",
            ]),
            false,
        ) {
            Route::QueueList { channel, profile } => {
                assert_eq!(channel.as_deref(), Some("cleanroom"));
                assert_eq!(profile.as_deref(), Some("engineering"));
            }
            _ => panic!("expected queue list"),
        }
        match route(&args(&["queue", "list", "--json"]), false) {
            Route::QueueList { channel, profile } => {
                assert!(channel.is_none());
                assert!(profile.is_none());
            }
            _ => panic!("expected an unfiltered queue list"),
        }
        match route(&args(&["queue", "list"]), false) {
            Route::Failure(error) => assert_eq!(error.code, "json_required"),
            _ => panic!("expected json_required"),
        }
        let operation_id = Uuid::new_v4().to_string();
        match route(&args(&["queue", "discard", &operation_id, "--json"]), false) {
            Route::QueueDiscard(id) => assert_eq!(id, operation_id),
            _ => panic!("expected queue discard"),
        }
        match route(
            &args(&["queue", "resubmit", &operation_id, "--json"]),
            false,
        ) {
            Route::QueueResubmit(id) => assert_eq!(id, operation_id),
            _ => panic!("expected queue resubmit"),
        }
        for command in ["discard", "resubmit"] {
            match route(&args(&["queue", command, "not-a-uuid", "--json"]), false) {
                Route::Failure(error) => assert_eq!(error.code, "invalid_payload"),
                _ => panic!("expected invalid_payload for {command}"),
            }
            match route(&args(&["queue", command, &operation_id]), false) {
                Route::Failure(error) => assert_eq!(error.code, "json_required"),
                _ => panic!("expected json_required for {command}"),
            }
        }
    }

    #[test]
    fn queue_is_forbidden_inside_an_agent_session() {
        match route(&args(&["queue", "list", "--json"]), true) {
            Route::Failure(error) => assert_eq!(error.code, "operator_forbidden"),
            _ => panic!("expected operator_forbidden"),
        }
    }

    #[test]
    fn doctor_parses_the_documented_flags() {
        match route(&args(&["doctor"]), false) {
            Route::Doctor(options) => {
                assert!(!options.json);
                assert!(options.bundle.is_none());
                assert!(!options.require_service);
            }
            _ => panic!("expected the doctor route"),
        }
        match route(
            &args(&[
                "doctor",
                "--json",
                "--bundle",
                "/tmp/diagnostics.json",
                "--require-service",
                "--setup",
                "--harness",
                "codex",
            ]),
            false,
        ) {
            Route::Doctor(options) => {
                assert!(options.json);
                assert_eq!(options.bundle.as_deref(), Some("/tmp/diagnostics.json"));
                assert!(options.require_service);
                assert!(options.setup);
                assert_eq!(options.harness.as_deref(), Some("codex"));
            }
            _ => panic!("expected the doctor route"),
        }
        for values in [
            &["doctor", "--json", "--json"][..],
            &["doctor", "--require-service", "--require-service"][..],
            &["doctor", "--bundle", "a", "--bundle", "b"][..],
            &["doctor", "--bundle"][..],
            &["doctor", "--bundle", "--json"][..],
            &["doctor", "--bundle", ""][..],
            &["doctor", "--setup", "--setup"][..],
            &["doctor", "--harness", "codex"][..],
            &["doctor", "--setup", "--harness", "unknown"][..],
        ] {
            match route(&args(values), false) {
                Route::Failure(error) => assert_eq!(error.code, "invalid_request", "{values:?}"),
                _ => panic!("expected invalid_request for {values:?}"),
            }
        }
        for values in [&["doctor", "--bogus"][..], &["doctor", "extra"][..]] {
            match route(&args(values), false) {
                Route::Failure(error) => {
                    assert_eq!(error.code, "unsupported_command", "{values:?}");
                }
                _ => panic!("expected unsupported_command for {values:?}"),
            }
        }
    }

    #[test]
    fn doctor_is_forbidden_inside_an_agent_session() {
        for values in [
            &["doctor"][..],
            &["doctor", "--json"][..],
            &["doctor", "--bundle", "/tmp/diagnostics.json"][..],
            &["doctor", "--help"][..],
        ] {
            match route(&args(values), true) {
                Route::Failure(error) => assert_eq!(error.code, "operator_forbidden", "{values:?}"),
                _ => panic!("expected operator_forbidden for {values:?}"),
            }
        }
    }

    #[test]
    fn history_is_forbidden_inside_an_agent_session() {
        for values in [
            &[
                "history",
                "preview",
                "--channel",
                "pilot",
                "--scope",
                "local",
                "--older-than",
                "90d",
                "--json",
            ][..],
            &["history", "preview", "--help"][..],
        ] {
            match route(&args(values), true) {
                Route::Failure(error) => assert_eq!(error.code, "operator_forbidden"),
                _ => panic!("expected operator_forbidden for {values:?}"),
            }
        }
    }

    #[test]
    fn printed_json_cannot_control_the_terminal() {
        let value = json!({"name": "a\u{9b}2J\u{7f}\u{202e}b\nc é"});
        for text in [value.to_string(), format!("{value:#}")] {
            let printed = printable(&text);
            assert!(!printed.contains(['\u{9b}', '\u{7f}', '\u{202e}']));
            let read: serde_json::Value = serde_json::from_str(&printed).expect("JSON");
            assert_eq!(read, value, "a program reads the same");
        }
    }

    #[test]
    fn a_client_timeout_explains_background_completion_and_how_to_check() {
        let late = |command: &str| {
            service_error_body(service::ServiceError::ClientTimeout {
                command: command.into(),
                operation_id: Some("op-1".into()),
            })
        };
        let claim = late("claim");
        assert_eq!(claim.operation_id.as_deref(), Some("op-1"));
        for change in [
            "claim",
            "send",
            "channel_leave",
            "bind",
            "queue_discard",
            "something_new",
        ] {
            let error = late(change);
            assert!(error.description.contains("may still"), "{change}");
            assert_eq!(
                error.details.unwrap()["may_have_happened"],
                true,
                "{change}"
            );
        }
        for read in ["profile_list", "status", "history_preview", "inbox"] {
            assert!(late(read).details.is_none(), "{read}");
        }
        let create = late("channel_create_remote");
        assert_eq!(create.code, "remote_unavailable");
        assert_eq!(create.exit_code(), 4);
        assert!(create.description.contains("complete in the background"));
        assert!(create.description.contains("postquay channel list --all"));

        let logout = late("profile_logout");
        assert_eq!(logout.code, "remote_unavailable");
        assert_eq!(logout.exit_code(), 4);
        assert!(logout.description.contains("complete in the background"));
        assert!(logout.description.contains("postquay profile list --all"));

        // A remote read has nothing to finish in the background.
        let list = late("channel_list");
        assert_eq!(list.code, "remote_unavailable");
        assert_eq!(list.exit_code(), 4);
        assert!(!list.description.contains("complete in the background"));
        assert!(list.description.contains("retry"));
    }

    #[test]
    fn job_status_is_an_operator_json_route() {
        let id = "00000000-0000-4000-8000-0000000000f1";
        match route(
            &args(&["job", "status", id, "--profile", "eng", "--json"]),
            false,
        ) {
            Route::Job(JobCommand::Status { profile, job_id }) => {
                assert_eq!(profile.as_deref(), Some("eng"));
                assert_eq!(job_id, id);
            }
            _ => panic!("expected the job status route"),
        }
        match route(&args(&["job", "status", id, "--json"]), false) {
            Route::Job(JobCommand::Status { profile, job_id }) => {
                assert_eq!(profile, None);
                assert_eq!(job_id, id);
            }
            _ => panic!("expected the profile-optional job status route"),
        }
        assert!(matches!(
            route(&args(&["job", "status", id]), false),
            Route::Failure(error) if error.code == "json_required"
        ));
        assert!(matches!(
            route(&args(&["job", "status", "not-a-uuid", "--json"]), false),
            Route::Failure(error) if error.code == "invalid_payload"
        ));
        assert!(matches!(
            route(&args(&["job", "status", id, "--json"]), true),
            Route::Failure(error) if error.code == "operator_forbidden"
        ));
        assert!(help().contains("postquay job status JOB_ID [--profile NAME] --json"));
    }

    #[test]
    fn a_policy_can_be_updated_and_a_local_one_takes_no_server_options() {
        let policy = |rest: &str| {
            let words = format!("history policy --channel pilot {rest} --json");
            route(&args(&words.split(' ').collect::<Vec<_>>()), false)
        };
        assert!(matches!(
            policy("--scope server --profile eng --update --older-than 30d --confirm X"),
            Route::History(HistoryCommand::Policy { update: true, .. })
        ));
        for refused in [
            "--scope local --update --older-than 30d",
            "--scope local --enable --older-than 30d --expires-in 30",
            "--scope local --enable --older-than 30d --confirm X",
            "--scope server --profile eng --update --enable --older-than 30d --confirm X",
        ] {
            assert!(matches!(policy(refused), Route::Failure(_)), "{refused}");
        }
        for family in ["history", "wake"] {
            assert!(matches!(
                route(&args(&[family]), false),
                Route::Failure(error) if error.code == "missing_command"
            ));
        }
    }

    /// A server is not trusted with the terminal of the person who reads this.
    #[test]
    fn a_refusal_cannot_control_the_terminal() {
        let told = explain(&serde_json::json!({
            "ok": false,
            "error": {"code": "bad\u{1b}[2J", "description": "a\u{1b}]0;title\u{7}b",
                      "details": {"name": "c\u{9b}31md"}},
        }));
        let escapes = |text: &str| {
            text.chars()
                .any(|character| character.is_control() && character != '\n')
        };
        assert!(!escapes(&told), "{told:?}");
        assert!(!escapes(&shown("\u{1b}[1mname")));
    }

    #[test]
    fn routes_history_status_cancel_and_server_apply() {
        let id = Uuid::new_v4().to_string();
        match route(&args(&["history", "status", &id, "--json"]), false) {
            Route::History(HistoryCommand::Status { profile, job_id }) => {
                assert_eq!(profile, None);
                assert_eq!(job_id, id);
            }
            _ => panic!("expected the history status route"),
        }
        match route(
            &args(&["history", "cancel", &id, "--profile", "eng", "--json"]),
            false,
        ) {
            Route::History(HistoryCommand::Cancel { profile, job_id }) => {
                assert_eq!(profile.as_deref(), Some("eng"));
                assert_eq!(job_id, id);
            }
            _ => panic!("expected the history cancel route"),
        }
        match route(
            &args(&[
                "history",
                "apply",
                "--profile",
                "eng",
                "--channel",
                "pilot",
                "--preview",
                &id,
                "--confirm",
                "TRIM pilot 12345678 1",
                "--json",
            ]),
            false,
        ) {
            Route::History(HistoryCommand::Apply {
                preview_id,
                channel,
                profile,
                confirm,
            }) => {
                assert_eq!(preview_id, id);
                assert_eq!(channel.as_deref(), Some("pilot"));
                assert_eq!(profile.as_deref(), Some("eng"));
                assert_eq!(confirm.as_deref(), Some("TRIM pilot 12345678 1"));
            }
            _ => panic!("expected the server history apply route"),
        }
        // A partial server apply is refused before dispatch.
        assert!(matches!(
            route(
                &args(&["history", "apply", "--channel", "pilot", "--preview", &id, "--json"]),
                false
            ),
            Route::Failure(error) if error.code == "invalid_request"
        ));
        assert!(help().contains("postquay history status JOB_ID"));
        assert!(help().contains("postquay history cancel JOB_ID"));
    }

    #[test]
    fn routes_detach_reattach_purge_and_purge_approve() {
        // `--keep-held` and `--discard-pending` are exclusive choices; the
        // pair is refused before dispatch so held work is never silently
        // discarded.
        assert!(matches!(
            route(
                &args(&[
                    "channel",
                    "detach",
                    "--profile",
                    "eng",
                    "--channel",
                    "remote",
                    "--keep-held",
                    "--discard-pending",
                    "--yes",
                ]),
                false,
            ),
            Route::Failure(error) if error.code == "invalid_request"
        ));
        match route(
            &args(&[
                "channel",
                "detach",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--keep-held",
                "--export",
                "/tmp/export",
                "--remove-cache",
                "--yes",
            ]),
            false,
        ) {
            Route::Channel(ChannelCommand::Detach {
                profile,
                channel,
                keep_held,
                discard_pending,
                export,
                remove_cache,
                yes,
            }) => {
                assert_eq!(profile, "eng");
                assert_eq!(channel, "remote");
                assert!(keep_held);
                assert!(!discard_pending);
                assert_eq!(export.as_deref(), Some("/tmp/export"));
                assert!(remove_cache);
                assert!(yes);
            }
            _ => panic!("expected the detach route"),
        }
        match route(
            &args(&[
                "channel",
                "reattach",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--root",
                "/tmp/ws",
                "--agent",
                "builder",
            ]),
            false,
        ) {
            Route::Channel(ChannelCommand::Reattach {
                profile,
                channel,
                root,
                agent,
                yes,
            }) => {
                assert_eq!(profile, "eng");
                assert_eq!(channel, "remote");
                assert_eq!(root.as_deref(), Some("/tmp/ws"));
                assert_eq!(agent.as_deref(), Some("builder"));
                assert!(!yes);
            }
            _ => panic!("expected the reattach route"),
        }
        match route(
            &args(&[
                "channel",
                "purge",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--ticket",
                "ticket",
                "--confirm",
                "PURGE remote 00000000",
                "--json",
            ]),
            false,
        ) {
            Route::Channel(ChannelCommand::Purge { confirm, .. }) => {
                assert_eq!(confirm.as_deref(), Some("PURGE remote 00000000"));
            }
            _ => panic!("expected the purge route"),
        }
        match route(
            &args(&[
                "channel",
                "purge-approve",
                "--profile",
                "eng",
                "--channel",
                "remote",
                "--ticket",
                "ticket",
                "--json",
            ]),
            false,
        ) {
            Route::Channel(ChannelCommand::PurgeApprove { ticket, .. }) => {
                assert_eq!(ticket, "ticket");
            }
            _ => panic!("expected the purge-approve route"),
        }
        // Archive and restore never accept `--yes`; the phrase comes from the
        // preview and a non-terminal run needs `--confirm`.
        for command in ["archive", "restore"] {
            assert!(matches!(
                route(
                    &args(&[
                        "channel",
                        command,
                        "--profile",
                        "eng",
                        "--channel",
                        "remote",
                        "--ticket",
                        "ticket",
                        "--confirm",
                        "ARCHIVE remote 00000000",
                        "--yes",
                    ]),
                    false
                ),
                Route::Failure(error) if error.code == "unsupported_command"
            ));
        }
        // The destructive routes are operator-only.
        for values in [
            &[
                "channel",
                "detach",
                "--profile",
                "eng",
                "--channel",
                "remote",
            ][..],
            &[
                "channel",
                "reattach",
                "--profile",
                "eng",
                "--channel",
                "remote",
            ][..],
            &[
                "channel",
                "purge",
                "--profile",
                "eng",
                "--channel",
                "remote",
            ][..],
            &[
                "channel",
                "purge-approve",
                "--profile",
                "eng",
                "--channel",
                "remote",
            ][..],
        ] {
            assert!(matches!(
                route(&args(values), true),
                Route::Failure(error) if error.code == "operator_forbidden"
            ));
        }
        let help = help();
        assert!(help.contains("postquay channel detach --profile NAME --channel NAME"));
        assert!(help.contains("postquay channel reattach --profile NAME --channel NAME"));
        assert!(help.contains("postquay channel purge --profile NAME --channel NAME --ticket"));
        assert!(help.contains("postquay channel purge-approve"));
        assert!(help.contains("never attachment"));
        assert!(help.contains("--keep-held preserves spool files"));
    }

    #[test]
    fn inbox_omits_the_limit_when_not_given_and_keeps_the_explicit_bound() {
        let (open, limit, cursor) = parse_inbox_args(&args(&["inbox", "--json"])).expect("parse");
        assert!(!open);
        assert_eq!(limit, None, "no --limit leaves the daemon default");
        assert_eq!(cursor, None);

        let (_, limit, _) =
            parse_inbox_args(&args(&["inbox", "--limit", "100", "--json"])).expect("parse");
        assert_eq!(limit, Some(100));
        for refused in ["0", "101"] {
            assert_eq!(
                parse_inbox_args(&args(&["inbox", "--limit", refused, "--json"]))
                    .expect_err("out of bounds")
                    .code,
                "invalid_payload",
                "{refused}"
            );
        }
    }

    #[test]
    fn maps_lifecycle_and_install_errors_to_stable_codes() {
        let lifecycle = service_error_body(service::ServiceError::Lifecycle(
            crate::lifecycle::LifecycleError::Invalid("test".into()),
        ));
        assert_eq!(lifecycle.code, "lifecycle_error");

        let conflict = service_error_body(service::ServiceError::Supervisor(
            supervisor::SupervisorError::Conflict("test".into()),
        ));
        assert_eq!(conflict.code, "unit_conflict");

        let unsupported = service_error_body(service::ServiceError::Supervisor(
            supervisor::SupervisorError::Unsupported,
        ));
        assert_eq!(unsupported.code, "unsupported_platform");

        let failed = service_error_body(service::ServiceError::Supervisor(
            supervisor::SupervisorError::Invalid("test".into()),
        ));
        assert_eq!(failed.code, "install_failed");
    }

    #[test]
    fn routes_legacy_inventory_and_requires_json() {
        let channel = "11111111-1111-4111-8111-111111111111";
        match route(
            &args(&[
                "legacy",
                "inventory",
                "--share",
                "/tmp/synthetic-share",
                "--channel-id",
                channel,
                "--json",
            ]),
            false,
        ) {
            Route::Legacy(LegacyCommand::Inventory { share, channel_id }) => {
                assert_eq!(share, "/tmp/synthetic-share");
                assert_eq!(channel_id.as_deref(), Some(channel));
            }
            _ => panic!("expected legacy inventory"),
        }
        match route(
            &args(&[
                "legacy",
                "inventory",
                "--share",
                "/tmp/synthetic-share",
                "--json",
            ]),
            false,
        ) {
            Route::Legacy(LegacyCommand::Inventory { channel_id, .. }) => {
                assert!(channel_id.is_none());
            }
            _ => panic!("expected legacy inventory"),
        }
        for values in [
            &["legacy", "inventory", "--share", "/tmp/synthetic-share"][..],
            &["legacy", "inventory", "--json"][..],
            &["legacy", "inventory", "--share"][..],
            &["legacy", "inventory", "--channel-id"][..],
            &[
                "legacy",
                "inventory",
                "--share",
                "a",
                "--share",
                "b",
                "--json",
            ][..],
            &["legacy", "inventory", "--share", "a", "--json", "--json"][..],
            &["legacy", "inventory", "--share", "a", "--bogus", "--json"][..],
            &["legacy", "inventory", "--share", "a", "extra", "--json"][..],
            &[
                "legacy",
                "inventory",
                "--share",
                "a",
                "--channel-id",
                "not-a-uuid",
                "--json",
            ][..],
            &["legacy", "status", "--share", "a", "--json"][..],
            &["legacy"][..],
        ] {
            match route(&args(values), false) {
                Route::Failure(error) => assert!(
                    matches!(
                        error.code,
                        "json_required"
                            | "invalid_request"
                            | "unsupported_command"
                            | "missing_command"
                    ),
                    "unexpected code {} for {values:?}",
                    error.code
                ),
                _ => panic!("expected a refusal for {values:?}"),
            }
        }
    }

    #[test]
    fn routes_legacy_cutover_actions_and_requires_out_for_export() {
        for action in [
            "plan",
            "freeze",
            "import-delta",
            "parity",
            "activate",
            "status",
        ] {
            match route(
                &args(&[
                    "legacy",
                    "cutover",
                    action,
                    "--channel",
                    "cleanroom",
                    "--json",
                ]),
                false,
            ) {
                Route::Legacy(LegacyCommand::Cutover {
                    action: got,
                    channel,
                    out,
                    accept_unresolved,
                }) => {
                    assert_eq!(got, action);
                    assert_eq!(channel, "cleanroom");
                    assert!(out.is_none());
                    assert!(accept_unresolved.is_none());
                }
                _ => panic!("expected cutover {action}"),
            }
        }
        match route(
            &args(&[
                "legacy",
                "cutover",
                "rollback-export",
                "--channel",
                "cleanroom",
                "--out",
                "/tmp/synthetic-bundle",
                "--json",
            ]),
            false,
        ) {
            Route::Legacy(LegacyCommand::Cutover {
                action,
                channel,
                out,
                accept_unresolved,
            }) => {
                assert_eq!(action, "rollback-export");
                assert_eq!(channel, "cleanroom");
                assert_eq!(out.as_deref(), Some("/tmp/synthetic-bundle"));
                assert!(accept_unresolved.is_none());
            }
            _ => panic!("expected rollback-export"),
        }
        for values in [
            &["legacy", "cutover", "plan", "--channel", "c"][..],
            &["legacy", "cutover", "plan", "--json"][..],
            &[
                "legacy",
                "cutover",
                "plan",
                "--channel",
                "c",
                "--share",
                "s",
                "--json",
            ][..],
            &[
                "legacy",
                "cutover",
                "plan",
                "--channel",
                "c",
                "--out",
                "o",
                "--json",
            ][..],
            &[
                "legacy",
                "cutover",
                "rollback-export",
                "--channel",
                "c",
                "--json",
            ][..],
            &["legacy", "cutover", "bogus", "--channel", "c", "--json"][..],
            &["legacy", "cutover"][..],
        ] {
            match route(&args(values), false) {
                Route::Failure(error) => assert!(
                    matches!(
                        error.code,
                        "json_required"
                            | "invalid_request"
                            | "unsupported_command"
                            | "missing_command"
                    ),
                    "unexpected code {} for {values:?}",
                    error.code
                ),
                _ => panic!("expected a refusal for {values:?}"),
            }
        }
    }

    #[test]
    fn routes_the_activate_unresolved_acceptance_count() {
        match route(
            &args(&[
                "legacy",
                "cutover",
                "activate",
                "--channel",
                "cleanroom",
                "--accept-unresolved",
                "1",
                "--json",
            ]),
            false,
        ) {
            Route::Legacy(LegacyCommand::Cutover {
                action,
                accept_unresolved,
                ..
            }) => {
                assert_eq!(action, "activate");
                assert_eq!(accept_unresolved, Some(1));
            }
            _ => panic!("expected activate with a count"),
        }
        for values in [
            &[
                "legacy",
                "cutover",
                "activate",
                "--channel",
                "c",
                "--accept-unresolved",
                "-1",
                "--json",
            ][..],
            &[
                "legacy",
                "cutover",
                "activate",
                "--channel",
                "c",
                "--accept-unresolved",
                "many",
                "--json",
            ][..],
            &[
                "legacy",
                "cutover",
                "activate",
                "--channel",
                "c",
                "--accept-unresolved",
                "1",
                "--accept-unresolved",
                "1",
                "--json",
            ][..],
            &[
                "legacy",
                "cutover",
                "plan",
                "--channel",
                "c",
                "--accept-unresolved",
                "1",
                "--json",
            ][..],
            &[
                "legacy",
                "cutover",
                "rollback-export",
                "--channel",
                "c",
                "--out",
                "o",
                "--accept-unresolved",
                "1",
                "--json",
            ][..],
        ] {
            match route(&args(values), false) {
                Route::Failure(error) => assert!(
                    matches!(error.code, "invalid_request" | "unsupported_command"),
                    "unexpected code {} for {values:?}",
                    error.code
                ),
                _ => panic!("expected a refusal for {values:?}"),
            }
        }
    }

    #[test]
    fn legacy_is_forbidden_inside_an_agent_session() {
        match route(
            &args(&[
                "legacy",
                "inventory",
                "--share",
                "/tmp/synthetic-share",
                "--json",
            ]),
            true,
        ) {
            Route::Failure(error) => assert_eq!(error.code, "operator_forbidden"),
            _ => panic!("expected operator_forbidden"),
        }
    }

    #[test]
    fn every_command_explains_itself() {
        let ask = |line: &str| {
            let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
            route(&args, false)
        };
        for line in [
            "here --help",
            "server -h",
            "channel leave --help",
            "self update --help",
            "role claim --help",
            "coordinator grant --help",
            "lock reclaim --help",
        ] {
            let Route::CommandHelp(command) = ask(line) else {
                panic!("{line} has no help");
            };
            let shown = command_help(&command);
            for usage in shown.lines().filter(|line| line.starts_with("  postquay")) {
                assert!(
                    usage.starts_with(&format!("  postquay {command}")),
                    "{usage}"
                );
            }
        }
        assert!(!command_help("server").contains("postquay serve ["));
        assert!(short_help().contains("postquay here") && short_help().lines().count() < 40);
        assert!(matches!(ask("run claude --help"), Route::Run { .. }));
        assert!(matches!(ask("nothing --help"), Route::Failure(_)));
    }

    #[test]
    fn a_refusal_reads_as_a_sentence_for_a_person() {
        let error = ErrorBody::new("pending_work", false, "Work is waiting.")
            .with_operation_id("op-1")
            .with_details(json!({"queued": 2, "approval_url": "https://a.test"}));
        let envelope = Envelope::failure(domain::request_id(), error).to_json();
        assert_eq!(
            explain(&envelope),
            "Work is waiting. (pending_work)\nOperation: op-1\nqueued: 2"
        );
    }

    #[test]
    fn an_agent_session_cannot_change_computers_or_owners() {
        for values in [
            &["device", "list"][..],
            &["agent", "rename", "infra", "ops"],
            &["agent", "assign", "infra", "sam"],
        ] {
            assert!(
                matches!(
                    route(&args(values), true),
                    Route::Failure(error) if error.code == "operator_forbidden"
                ),
                "{values:?}"
            );
        }
    }

    #[test]
    fn a_flag_is_given_once_and_never_swallows_the_next_one() {
        let parse = |values: &[&str]| parse_command_args(&args(values), &["profile"], &["json"]);
        assert!(parse(&["--profile", "ops", "--json"]).is_ok());
        assert!(parse(&["--profile", "--json"]).is_err());
        assert!(parse(&["--profile", "ops", "--profile", "dev"]).is_err());
    }

    #[test]
    fn every_error_exits_the_same_way_wherever_it_was_found() {
        for error in [
            ErrorBody::release_replay(),
            ErrorBody::confirmation_required(),
        ] {
            assert_eq!(service_exit_code(error.code), error.exit_code());
        }
        for (code, exit) in [
            ("being_sent", 4),
            ("download_failed", 4),
            ("upload_offset_mismatch", 6),
            ("ambiguous_profile", 3),
            ("update_health_failed", 8),
        ] {
            assert_eq!(service_exit_code(code), exit, "{code}");
        }
    }

    #[test]
    fn a_busy_server_does_not_end_a_connect_for_good() {
        for code in ["queue_full", "shutdown_timeout", "internal_error"] {
            let error = auth_server_error(503, &serde_json::json!({"error": {"code": code}}));
            assert!(error.retryable, "{code}");
            assert_eq!(error.exit_code(), 4, "{code}");
        }
        // A proxy in front of a server that restarts answers with nothing.
        for (status, again) in [(502, true), (503, true), (504, true), (404, false)] {
            let error = auth_server_error(status, &serde_json::Value::Null);
            assert_eq!(error.retryable, again, "{status}");
        }
        let odd = auth_server_error(400, &serde_json::json!({"error": {"code": "other"}}));
        assert_eq!((odd.code, odd.retryable), ("invalid_response", false));
    }

    #[test]
    fn confirmation_required_descriptions_and_sanitized_notes() {
        let generic = ClientError::ConfirmationRequired.to_error_body();
        assert!(!generic.description.contains("Saving a profile"));
        assert!(generic.description.contains("--yes"));
        let dirty = "ok\rfake\u{202e}notes";
        let clean = crate::terminal_text::sanitize_lines(dirty, usize::MAX).0;
        assert!(!clean.contains('\r'));
        assert!(!clean.contains('\u{202e}'));
    }

    #[test]
    fn route_coordination_accepts_permuted_flags_and_requires_json() {
        let holder = "00000000-0000-4000-8000-000000000001";
        let preview = "00000000-0000-4000-8000-000000000002";
        // CLI38-003: duty create accepts permuted flags and optional --holder.
        let duty_args: Vec<String> = [
            "duty",
            "create",
            "--channel",
            "cleanroom",
            "--name",
            "review",
            "--holder",
            holder,
            "--profile",
            "engineering",
            "--json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        match route_coordination(&duty_args) {
            Route::CoordinationDutyCreate {
                profile,
                channel,
                name,
                holder: got_holder,
            } => {
                assert_eq!(profile, "engineering");
                assert_eq!(channel, "cleanroom");
                assert_eq!(name, "review");
                assert_eq!(got_holder.as_deref(), Some(holder));
            }
            _ => panic!("expected CoordinationDutyCreate"),
        }
        // Missing --json returns json_required instead of unsupported_command.
        let no_json: Vec<String> = [
            "duty",
            "create",
            "--profile",
            "engineering",
            "--channel",
            "cleanroom",
            "--name",
            "review",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        match route_coordination(&no_json) {
            Route::Failure(err) => assert_eq!(err.code, "json_required"),
            _ => panic!("expected json_required"),
        }
        // CLI38-003: override accepts permuted flags including --reconcile-required anywhere.
        let ov_args: Vec<String> = [
            "override",
            "--reconcile-required",
            "--confirm",
            "OVERRIDE cleanroom 00000000",
            "--reason",
            "handover",
            "--preview",
            preview,
            "--channel",
            "cleanroom",
            "--profile",
            "engineering",
            "--json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        match route_coordination(&ov_args) {
            Route::CoordinationOverride {
                profile,
                channel,
                preview_id,
                reason,
                confirm,
                reconcile_required,
            } => {
                assert_eq!(profile, "engineering");
                assert_eq!(channel, "cleanroom");
                assert_eq!(preview_id, preview);
                assert_eq!(reason, "handover");
                assert_eq!(confirm, "OVERRIDE cleanroom 00000000");
                assert!(reconcile_required);
            }
            _ => panic!("expected CoordinationOverride"),
        }
        // Invalid preview UUID returns invalid_payload.
        let bad_ov: Vec<String> = [
            "override",
            "--profile",
            "engineering",
            "--channel",
            "cleanroom",
            "--preview",
            "not-a-uuid",
            "--reason",
            "r",
            "--confirm",
            "c",
            "--json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        match route_coordination(&bad_ov) {
            Route::Failure(err) => assert_eq!(err.code, "invalid_payload"),
            _ => panic!("expected invalid_payload"),
        }

        // CLI39-001: override-preview rejects flag-value smuggling across
        // `--work`/`--duty`, returns `json_required` when `--json` is omitted,
        // rejects `--work --json`, and accepts repeated/permuted flags.
        let smuggled: Vec<String> = [
            "override-preview",
            "--profile",
            "--work",
            holder,
            "prod",
            "--channel",
            "ops",
            "--target",
            preview,
            "--json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        match route_coordination(&smuggled) {
            Route::Failure(err) => assert_eq!(err.code, "unsupported_command"),
            _ => panic!("expected unsupported_command for smuggled --profile value"),
        }
        let smuggled_flag_value: Vec<String> = [
            "override-preview",
            "--profile",
            "--include-coordinator",
            "--channel",
            "ops",
            "--target",
            preview,
            "--work",
            holder,
            "--json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        match route_coordination(&smuggled_flag_value) {
            Route::Failure(err) => assert_eq!(err.code, "unsupported_command"),
            _ => panic!("expected unsupported_command when --profile value starts with --"),
        }
        let preview_no_json: Vec<String> = [
            "override-preview",
            "--profile",
            "ops",
            "--channel",
            "cleanroom",
            "--target",
            preview,
            "--include-coordinator",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        match route_coordination(&preview_no_json) {
            Route::Failure(err) => assert_eq!(err.code, "json_required"),
            _ => panic!("expected json_required for override-preview without --json"),
        }
        let work_flag_val: Vec<String> = [
            "override-preview",
            "--profile",
            "ops",
            "--channel",
            "cleanroom",
            "--target",
            preview,
            "--work",
            "--json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        match route_coordination(&work_flag_val) {
            Route::Failure(err) => assert_eq!(err.code, "unsupported_command"),
            _ => panic!("expected unsupported_command for --work --json"),
        }
        let valid_preview: Vec<String> = [
            "override-preview",
            "--work",
            holder,
            "--duty",
            preview,
            "--channel",
            "cleanroom",
            "--target",
            preview,
            "--profile",
            "ops",
            "--work",
            preview,
            "--json",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        match route_coordination(&valid_preview) {
            Route::CoordinationOverridePreview {
                profile,
                channel,
                target,
                work,
                duties,
                ..
            } => {
                assert_eq!(profile, "ops");
                assert_eq!(channel, "cleanroom");
                assert_eq!(target, preview);
                assert_eq!(work, vec![holder.to_owned(), preview.to_owned()]);
                assert_eq!(duties, vec![preview.to_owned()]);
            }
            _ => panic!("expected CoordinationOverridePreview"),
        }
    }

    #[test]
    fn cycle44_job_history_and_queue_flag_order_and_missing_ids() {
        let id = "00000000-0000-4000-8000-0000000000f1";

        // 1. Missing ID with --json must never falsely report json_required.
        for (label, route) in [
            (
                "job status --json",
                route_job(&["status".into(), "--json".into()]),
            ),
            (
                "history status --json",
                route_history(&["status".into(), "--json".into()]),
            ),
            (
                "history cancel --json",
                route_history(&["cancel".into(), "--json".into()]),
            ),
        ] {
            match route {
                Route::Failure(err) => assert_eq!(
                    err.code, "unsupported_command",
                    "{label} must not return json_required"
                ),
                _ => panic!("{label}: expected Failure"),
            }
        }

        // 2. Permuted --profile / --json before JOB_ID must route cleanly.
        assert!(matches!(
            route_job(&[
                "status".into(),
                "--profile".into(),
                "eng".into(),
                id.into(),
                "--json".into(),
            ]),
            Route::Job(JobCommand::Status {
                profile: Some(ref p),
                ref job_id,
            }) if p == "eng" && job_id == id
        ));
        assert!(matches!(
            route_history(&[
                "status".into(),
                "--profile".into(),
                "eng".into(),
                id.into(),
                "--json".into(),
            ]),
            Route::History(HistoryCommand::Status {
                profile: Some(ref p),
                ref job_id,
            }) if p == "eng" && job_id == id
        ));
        assert!(matches!(
            route_history(&[
                "cancel".into(),
                "--profile".into(),
                "eng".into(),
                id.into(),
                "--json".into(),
            ]),
            Route::History(HistoryCommand::Cancel {
                profile: Some(ref p),
                ref job_id,
            }) if p == "eng" && job_id == id
        ));

        // 3. queue discard/resubmit without --json must return json_required,
        //    and --json before operation_id must route cleanly.
        for op in ["discard", "resubmit"] {
            match route_queue(&[op.into(), id.into()]) {
                Route::Failure(err) => assert_eq!(err.code, "json_required", "queue {op}"),
                _ => panic!("queue {op}: expected json_required"),
            }
        }
        assert!(matches!(
            route_queue(&["discard".into(), "--json".into(), id.into()]),
            Route::QueueDiscard(ref op_id) if op_id == id
        ));
        assert!(matches!(
            route_queue(&["resubmit".into(), "--json".into(), id.into()]),
            Route::QueueResubmit(ref op_id) if op_id == id
        ));
    }

    #[test]
    fn cycle45_wake_status_rejects_binding_with_profile() {
        let id = "00000000-0000-4000-8000-000000000099";
        match route_wake(&[
            "status".into(),
            "--binding".into(),
            id.into(),
            "--profile".into(),
            "eng".into(),
            "--json".into(),
        ]) {
            Route::Failure(err) => assert_eq!(
                err.code, "invalid_request",
                "wake status --binding --profile must fail with invalid_request"
            ),
            _ => panic!("expected invalid_request"),
        }
    }

    #[test]
    fn cycle55_cli_flags_and_wants_json_handle_double_dash() {
        let words = |text: &str| -> Vec<String> { text.split(' ').map(str::to_owned).collect() };
        let binding = "00000000-0000-4000-8000-000000000001";

        // Six hand-written routers must fail closed with unsupported_command
        // whenever literal `--` follows a value flag or stands alone.
        for line in [
            "queue list --channel -- --profile --json --json",
            "queue list -- --json",
            &format!(
                "wake configure --binding {binding} --enable --host -- --launcher --yes --yes --enable --json --json"
            ),
            "skills plan --host -- --project --force --json",
            "history preview --channel -- --scope local --before --json --json",
            "legacy attach --share -- --role OWNER --channel c --map --json --json",
            "serve --config -- --check-config",
        ] {
            let argv = words(line);
            assert!(!flags_are_clear(&argv[1..]), "flags_are_clear: {line}");
            match route(&argv, false) {
                Route::Failure(err) => assert_eq!(err.code, "unsupported_command", "{line}"),
                _ => panic!("expected unsupported_command for `{line}`"),
            }
        }

        // `--launcher-arg --` followed by `--json` on `wake configure` still works.
        let wake_ok = words(&format!(
            "wake configure --binding {binding} --enable --host codex --launcher /opt/postquay --launcher-arg -- --yes --json"
        ));
        assert!(flags_are_clear(&wake_ok[1..]));
        assert!(wants_json(&wake_ok));
        assert!(matches!(
            route(&wake_ok, false),
            Route::Wake(WakeCommand::Configure { .. })
        ));

        // `wants_json` stops at `--` only for `session launch`, not other commands.
        assert!(!wants_json(&words(&format!(
            "session launch --binding {binding} -- tool --json"
        ))));
        assert!(wants_json(&words("queue list --channel -- --json")));
        assert!(wants_json(&words("channel create foo --agent -- --json")));
    }
}
