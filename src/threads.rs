//! Conversation kinds, reply rules and derived thread state (F-027).
//!
//! One rule set is shared by the server commit (`src/server/messages.rs`) and
//! the local journal (`src/messages.rs`) so the accepted parent/actor table and
//! the derived state cannot drift. Thread state is never stored: both sides
//! scan the thread's messages in committed event order and derive the same
//! answer.
//!
//! A status message carries its bounded state marker in the `subject` column,
//! because schema 006 and local schema 7 already have that column and F-027
//! adds no migration (S4-R8). `blocked` is the only marker that changes the
//! derived state; any other marker leaves it unchanged.

pub const QUESTION: &str = "question";
pub const CLARIFICATION: &str = "clarification";
/// Goes with `invalid_parent` when the message is there but takes no such reply.
pub const NOT_ANSWERABLE: &str = "not_answerable";
pub const ACK: &str = "ack";
pub const ANSWER: &str = "answer";
pub const RESOLUTION: &str = "resolution";
pub const STATUS: &str = "status";

/// The six documented message kinds, in table order.
pub const KINDS: &[&str] = &[QUESTION, CLARIFICATION, ACK, ANSWER, RESOLUTION, STATUS];

/// The only status marker that changes the derived state.
pub const STATUS_BLOCKED: &str = "blocked";
/// The bounded length of a status marker.
pub const MAX_STATUS_MARKER: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    Open,
    Acknowledged,
    WaitingForClarification,
    Blocked,
    Answered,
    Resolved,
}

impl ThreadState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Acknowledged => "acknowledged",
            Self::WaitingForClarification => "waiting_for_clarification",
            Self::Blocked => "blocked",
            Self::Answered => "answered",
            Self::Resolved => "resolved",
        }
    }
}

/// One committed message as both rule engines see it. `account_id` is the
/// immutable attribution-snapshot account of the sender, never the current
/// profile or roster row (S4-R6). `visible` is false only on the server for a
/// message below the caller's `visible_from_seq`; the parent lookup refuses it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadMessage {
    pub message_id: String,
    pub parent_id: Option<String>,
    pub thread_id: String,
    pub sender_agent_id: String,
    pub recipient_agent_id: Option<String>,
    pub kind: String,
    pub subject: String,
    pub account_id: String,
    pub visible: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplyRuleError {
    /// The parent is unknown, invisible, or not in this thread.
    InvalidParent,
    /// The caller may not acknowledge, answer, clarify or resolve this thread.
    NotRequester,
    /// The thread already committed a resolution; it is terminal.
    ThreadResolved,
    /// A resolution needs at least one substantive answer first.
    ThreadNotAnswered,
}

pub fn is_kind(kind: &str) -> bool {
    KINDS.contains(&kind)
}

/// The root question's sender agent and attribution-snapshot account. A
/// standalone `status` thread has no requester because it is informational.
pub fn requester(thread: &[ThreadMessage]) -> Option<(&str, &str)> {
    let root = root_of(thread)?;
    if root.kind != QUESTION {
        return None;
    }
    Some((root.sender_agent_id.as_str(), root.account_id.as_str()))
}

pub fn root_of(thread: &[ThreadMessage]) -> Option<&ThreadMessage> {
    thread.iter().find(|message| message.parent_id.is_none())
}

/// Whether a message was sent by the requester agent, whatever account
/// currently holds it. `ack` and `answer` count as requester messages on this
/// test (S4-R5), so an F-064 reassignment cannot let the new holder
/// acknowledge or answer the departed requester's own question.
fn sent_by_requester_agent(message: &ThreadMessage, requester_agent: &str) -> bool {
    message.sender_agent_id == requester_agent
}

/// Whether a caller is the requester identity: the root question's sender
/// agent together with the account in its immutable attribution snapshot
/// (S4-R6). Only `resolution` authority uses this stricter test.
fn is_requester_identity(message: &ThreadMessage, agent: &str, account: &str) -> bool {
    message.sender_agent_id == agent && message.account_id == account
}

/// Derive the thread state from ordered messages. `thread` must be in committed
/// event order and include the root question. A standalone `status` thread is
/// informational and always reports `open`.
pub fn derive_state(thread: &[ThreadMessage]) -> ThreadState {
    let Some(root) = root_of(thread) else {
        return ThreadState::Open;
    };
    if root.kind != QUESTION {
        return ThreadState::Open;
    }
    derive_for(thread, root.sender_agent_id.as_str())
}

fn derive_for(thread: &[ThreadMessage], requester_agent: &str) -> ThreadState {
    let mut latest_status: Option<&str> = None;
    let mut latest_clarification: Option<usize> = None;
    let mut latest_answer: Option<usize> = None;
    let mut latest_ack: Option<usize> = None;
    let mut resolved = false;
    for (index, message) in thread.iter().enumerate() {
        let by_requester = sent_by_requester_agent(message, requester_agent);
        match message.kind.as_str() {
            RESOLUTION => resolved = true,
            STATUS => latest_status = Some(message.subject.as_str()),
            CLARIFICATION => latest_clarification = Some(index),
            ANSWER if !by_requester => latest_answer = Some(index),
            ACK if !by_requester => latest_ack = Some(index),
            _ => {}
        }
    }
    if resolved {
        return ThreadState::Resolved;
    }
    if latest_status == Some(STATUS_BLOCKED) {
        return ThreadState::Blocked;
    }
    if let Some(answer) = latest_answer
        && latest_clarification.is_none_or(|clarification| answer > clarification)
    {
        return ThreadState::Answered;
    }
    if latest_clarification.is_some() {
        return ThreadState::WaitingForClarification;
    }
    if let Some(ack) = latest_ack {
        // Only a valid non-requester answer (or a clarification, already
        // handled above) cancels the acknowledgement. A requester-agent answer
        // cannot exist through either rule engine, and if it did it must not
        // make the thread look open.
        let later = thread.iter().enumerate().any(|(index, message)| {
            index > ack
                && message.kind.as_str() == ANSWER
                && !sent_by_requester_agent(message, requester_agent)
        });
        if !later {
            return ThreadState::Acknowledged;
        }
    }
    ThreadState::Open
}

/// The state after appending one new reply. The synthetic message carries the
/// caller's attribution account and, for a status, the bounded marker.
fn state_after(
    thread: &[ThreadMessage],
    requester_agent: &str,
    kind: &str,
    caller_agent: &str,
    caller_account: &str,
    status_marker: &str,
) -> ThreadState {
    let mut with_new = thread.to_vec();
    with_new.push(ThreadMessage {
        message_id: String::new(),
        parent_id: Some(String::new()),
        thread_id: String::new(),
        sender_agent_id: caller_agent.to_owned(),
        recipient_agent_id: None,
        kind: kind.to_owned(),
        subject: status_marker.to_owned(),
        account_id: caller_account.to_owned(),
        visible: true,
    });
    derive_for(&with_new, requester_agent)
}

/// Validate one reply against the kind/parent/actor table and return the state
/// the thread reaches if it commits. `work_holder` is the current durable holder
/// of the thread root's work row when one exists (F-036): it may acknowledge and
/// answer or ask back in place of the original recipient, never resolve. `status_marker` is
/// the bounded marker for a `status` reply and empty for every other kind.
pub fn validate_reply(
    kind: &str,
    reply_to: &str,
    caller_agent: &str,
    caller_account: &str,
    thread: &[ThreadMessage],
    work_holder: Option<&str>,
    status_marker: &str,
) -> Result<ThreadState, ReplyRuleError> {
    let Some(parent) = thread.iter().find(|message| message.message_id == reply_to) else {
        return Err(ReplyRuleError::InvalidParent);
    };
    if !parent.visible {
        return Err(ReplyRuleError::InvalidParent);
    }
    let Some(root) = root_of(thread) else {
        return Err(ReplyRuleError::InvalidParent);
    };
    if root.thread_id != parent.thread_id {
        return Err(ReplyRuleError::InvalidParent);
    }
    // Only a question roots a conversation that can be acknowledged, answered
    // or resolved. A standalone status thread is informational.
    if root.kind != QUESTION && matches!(kind, ACK | ANSWER | RESOLUTION) {
        return Err(ReplyRuleError::InvalidParent);
    }
    let requester_agent = root.sender_agent_id.as_str();
    let caller_is_requester_agent = sent_by_requester_agent(root, caller_agent);
    let caller_is_requester_identity = is_requester_identity(root, caller_agent, caller_account);
    let state = if root.kind == QUESTION {
        derive_for(thread, requester_agent)
    } else {
        ThreadState::Open
    };
    if state == ThreadState::Resolved {
        return Err(ReplyRuleError::ThreadResolved);
    }
    let open_question = root.kind == QUESTION
        && work_holder.is_none()
        && root.recipient_agent_id.is_none()
        && parent.recipient_agent_id.is_none();
    let participant = open_question
        || caller_agent == requester_agent
        || work_holder == Some(caller_agent)
        || root.recipient_agent_id.as_deref() == Some(caller_agent)
        || thread.iter().any(|message| {
            message.sender_agent_id == caller_agent
                || message.recipient_agent_id.as_deref() == Some(caller_agent)
        });
    // A transfer moves the durable work holder without rewriting the thread's
    // messages, so on an assigned thread the current holder answers in place of
    // the original recipient: the old recipient no longer may, and the requester
    // still may not. A thread without an assigned work row (a broadcast, a
    // standalone status, a pre-008 thread or the local journal) keeps the F-027
    // recipient rule. Resolution rights never move (S4-R6).
    let assigned = root.kind == QUESTION && work_holder.is_some();
    let caller_is_assignee = assigned && work_holder == Some(caller_agent);
    match kind {
        ACK => {
            // Never acknowledge an acknowledgement or resolution: the parent
            // shape is checked before the actor rule.
            if !matches!(parent.kind.as_str(), QUESTION | CLARIFICATION) {
                return Err(ReplyRuleError::InvalidParent);
            }
            // The requester agent cannot acknowledge its own question, even
            // when a reassignment moved it to another account (S4-R5).
            if caller_is_requester_agent {
                return Err(ReplyRuleError::NotRequester);
            }
            if assigned {
                if !caller_is_assignee {
                    return Err(ReplyRuleError::NotRequester);
                }
            } else {
                if let Some(recipient) = parent.recipient_agent_id.as_deref()
                    && recipient != caller_agent
                {
                    return Err(ReplyRuleError::InvalidParent);
                }
                if let Some(recipient) = root.recipient_agent_id.as_deref()
                    && recipient != caller_agent
                {
                    return Err(ReplyRuleError::NotRequester);
                }
            }
            Ok(state_after(
                thread,
                requester_agent,
                kind,
                caller_agent,
                caller_account,
                "",
            ))
        }
        ANSWER => {
            // The answerer rule comes first: a requester agent's own answer is
            // refused even when the parent is addressed to it or a
            // reassignment moved it to another account (S4-R5).
            if caller_is_requester_agent {
                return Err(ReplyRuleError::NotRequester);
            }
            if !matches!(parent.kind.as_str(), QUESTION | CLARIFICATION) {
                return Err(ReplyRuleError::InvalidParent);
            }
            if assigned {
                if !caller_is_assignee {
                    return Err(ReplyRuleError::NotRequester);
                }
            } else {
                if let Some(recipient) = parent.recipient_agent_id.as_deref()
                    && recipient != caller_agent
                {
                    return Err(ReplyRuleError::InvalidParent);
                }
                if let Some(recipient) = root.recipient_agent_id.as_deref()
                    && recipient != caller_agent
                {
                    return Err(ReplyRuleError::NotRequester);
                }
            }
            Ok(state_after(
                thread,
                requester_agent,
                kind,
                caller_agent,
                caller_account,
                "",
            ))
        }
        CLARIFICATION => {
            if parent.kind.as_str() == RESOLUTION {
                return Err(ReplyRuleError::InvalidParent);
            }
            if !participant {
                return Err(ReplyRuleError::NotRequester);
            }
            Ok(state_after(
                thread,
                requester_agent,
                kind,
                caller_agent,
                caller_account,
                "",
            ))
        }
        STATUS => {
            if !participant {
                return Err(ReplyRuleError::NotRequester);
            }
            Ok(state_after(
                thread,
                requester_agent,
                kind,
                caller_agent,
                caller_account,
                status_marker,
            ))
        }
        RESOLUTION => {
            // Resolution authority is the stricter requester identity: the
            // root question's sender agent and its attribution-snapshot
            // account, both matching (S4-R6).
            if !caller_is_requester_identity {
                return Err(ReplyRuleError::NotRequester);
            }
            let answered = thread.iter().any(|message| {
                message.kind == ANSWER && !sent_by_requester_agent(message, requester_agent)
            });
            if !answered {
                return Err(ReplyRuleError::ThreadNotAnswered);
            }
            Ok(ThreadState::Resolved)
        }
        _ => Err(ReplyRuleError::InvalidParent),
    }
}

/// The recipient the server or local journal stores for a reply. A reply is
/// addressed to its parent's sender, except a clarification the caller sends on
/// its own message: that addresses the other participant so it can be answered.
/// Work that changed hands addresses its current holder, also when the requester
/// asks about what an earlier one wrote. A broadcast question, and work that went
/// back to the queue, keep `None`, which lets any active non-requester answer.
/// `returned` says that nobody holds the work, and `author_left` that whoever
/// wrote the parent can no longer be asked.
pub fn reply_recipient(
    kind: &str,
    thread: &[ThreadMessage],
    parent: &ThreadMessage,
    caller_agent: &str,
    work_holder: Option<&str>,
    returned: bool,
    author_left: bool,
) -> Option<String> {
    let Some(root) = root_of(thread) else {
        return Some(parent.sender_agent_id.clone());
    };
    let requester = root.sender_agent_id.as_str();
    let own = parent.sender_agent_id == caller_agent;
    if caller_agent == requester {
        let asks_on = kind == CLARIFICATION && (work_holder.is_some() || author_left);
        if own || asks_on {
            return work_holder
                .map(str::to_owned)
                .or_else(|| root.recipient_agent_id.clone().filter(|_| !returned));
        }
    } else if own
        // What an earlier holder asked the requester is answered to the requester.
        || (matches!(kind, ACK | ANSWER) && parent.recipient_agent_id.as_deref() == Some(requester))
    {
        return Some(requester.to_owned());
    }
    Some(parent.sender_agent_id.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(
        id: &str,
        parent: Option<&str>,
        thread: &str,
        sender: &str,
        recipient: Option<&str>,
        kind: &str,
        account: &str,
    ) -> ThreadMessage {
        ThreadMessage {
            message_id: id.to_owned(),
            parent_id: parent.map(str::to_owned),
            thread_id: thread.to_owned(),
            sender_agent_id: sender.to_owned(),
            recipient_agent_id: recipient.map(str::to_owned),
            kind: kind.to_owned(),
            subject: String::new(),
            account_id: account.to_owned(),
            visible: true,
        }
    }

    fn status(
        id: &str,
        parent: Option<&str>,
        thread: &str,
        sender: &str,
        marker: &str,
    ) -> ThreadMessage {
        let mut value = message(id, parent, thread, sender, None, STATUS, "account-a");
        value.subject = marker.to_owned();
        value
    }

    fn root() -> ThreadMessage {
        message("root", None, "root", "a", Some("b"), QUESTION, "account-a")
    }

    fn assert_state(kinds: &[(&str, &str, bool, &str)], expected: ThreadState) {
        let mut thread = vec![root()];
        for (index, (kind, sender, requester, marker)) in kinds.iter().enumerate() {
            let mut value = message(
                &format!("m{index}"),
                Some("root"),
                "root",
                sender,
                None,
                kind,
                if *requester { "account-a" } else { "account-b" },
            );
            value.subject = (*marker).to_owned();
            thread.push(value);
        }
        assert_eq!(derive_state(&thread), expected, "{kinds:?}");
    }

    #[test]
    fn derives_every_state_from_ordered_messages() {
        assert_state(&[], ThreadState::Open);
        assert_state(&[(ACK, "b", false, "")], ThreadState::Acknowledged);
        assert_state(
            &[(ACK, "b", false, ""), (CLARIFICATION, "a", true, "")],
            ThreadState::WaitingForClarification,
        );
        assert_state(
            &[(CLARIFICATION, "a", true, ""), (ANSWER, "b", false, "")],
            ThreadState::Answered,
        );
        assert_state(&[(STATUS, "a", true, "blocked")], ThreadState::Blocked);
        assert_state(
            &[(ANSWER, "b", false, ""), (RESOLUTION, "a", true, "")],
            ThreadState::Resolved,
        );
        assert_state(
            &[(ANSWER, "b", false, ""), (ACK, "b", false, "")],
            ThreadState::Answered,
        );
    }

    #[test]
    fn a_status_other_than_blocked_leaves_the_state_unchanged() {
        assert_state(
            &[(ACK, "b", false, ""), (STATUS, "b", false, "open")],
            ThreadState::Acknowledged,
        );
        assert_state(
            &[(STATUS, "a", true, "blocked"), (STATUS, "a", true, "open")],
            ThreadState::Open,
        );
        assert_state(
            &[(STATUS, "a", true, "blocked"), (ANSWER, "b", false, "")],
            ThreadState::Blocked,
        );
    }

    #[test]
    fn a_requester_reply_never_marks_the_thread_answered() {
        assert_state(
            &[(CLARIFICATION, "a", true, ""), (ANSWER, "a", true, "")],
            ThreadState::WaitingForClarification,
        );
        assert_state(&[(ANSWER, "a", true, "")], ThreadState::Open);
        // A requester-agent answer cannot cancel an earlier acknowledgement.
        assert_state(
            &[(ACK, "b", false, ""), (ANSWER, "a", true, "")],
            ThreadState::Acknowledged,
        );
    }

    #[test]
    fn a_late_status_after_resolution_stays_resolved() {
        assert_state(
            &[
                (ANSWER, "b", false, ""),
                (RESOLUTION, "a", true, ""),
                (STATUS, "a", true, "open"),
            ],
            ThreadState::Resolved,
        );
    }

    #[test]
    fn a_transferred_work_holder_answers_and_resolution_stays_with_the_requester() {
        let thread = vec![root()];
        // After the transfer the work row names "c": it may acknowledge and
        // answer in place of the original recipient "b".
        assert_eq!(
            validate_reply(ACK, "root", "c", "account-c", &thread, Some("c"), ""),
            Ok(ThreadState::Acknowledged)
        );
        assert_eq!(
            validate_reply(ANSWER, "root", "c", "account-c", &thread, Some("c"), ""),
            Ok(ThreadState::Answered)
        );
        // The original recipient no longer may, even though the root still names
        // it; a transfer never rewrites a message row.
        assert_eq!(
            validate_reply(ACK, "root", "b", "account-b", &thread, Some("c"), ""),
            Err(ReplyRuleError::NotRequester)
        );
        assert_eq!(
            validate_reply(ANSWER, "root", "b", "account-b", &thread, Some("c"), ""),
            Err(ReplyRuleError::NotRequester)
        );
        // The requester agent still cannot acknowledge or answer its own work.
        assert_eq!(
            validate_reply(ANSWER, "root", "a", "account-a", &thread, Some("c"), ""),
            Err(ReplyRuleError::NotRequester)
        );
        // Resolution does not move: the successor and its account are refused,
        // and the original requester's identity still resolves.
        let answered = vec![
            root(),
            message(
                "answer",
                Some("root"),
                "root",
                "c",
                None,
                ANSWER,
                "account-c",
            ),
        ];
        assert_eq!(
            validate_reply(
                RESOLUTION,
                "answer",
                "c",
                "account-c",
                &answered,
                Some("c"),
                ""
            ),
            Err(ReplyRuleError::NotRequester)
        );
        assert_eq!(
            validate_reply(
                RESOLUTION,
                "answer",
                "a",
                "account-a",
                &answered,
                Some("c"),
                ""
            ),
            Ok(ThreadState::Resolved)
        );
        // Without an assigned work row the local/pre-008 rule is unchanged.
        assert_eq!(
            validate_reply(ACK, "root", "b", "account-b", &thread, None, ""),
            Ok(ThreadState::Acknowledged)
        );
    }

    #[test]
    fn the_reply_table_enforces_the_answerer_and_requester_rules() {
        let thread = vec![root()];
        // The requester cannot acknowledge or answer its own question.
        assert_eq!(
            validate_reply(ACK, "root", "a", "account-a", &thread, None, ""),
            Err(ReplyRuleError::NotRequester)
        );
        assert_eq!(
            validate_reply(ANSWER, "root", "a", "account-a", &thread, None, ""),
            Err(ReplyRuleError::NotRequester)
        );
        // The addressed recipient may acknowledge and answer.
        assert_eq!(
            validate_reply(ACK, "root", "b", "account-b", &thread, None, ""),
            Ok(ThreadState::Acknowledged)
        );
        assert_eq!(
            validate_reply(ANSWER, "root", "b", "account-b", &thread, None, ""),
            Ok(ThreadState::Answered)
        );
        // A third member cannot acknowledge a question addressed to b: the
        // parent is not addressed to them.
        assert_eq!(
            validate_reply(ACK, "root", "c", "account-c", &thread, None, ""),
            Err(ReplyRuleError::InvalidParent)
        );
        // A parent outside the thread is invalid.
        assert_eq!(
            validate_reply(ACK, "missing", "b", "account-b", &thread, None, ""),
            Err(ReplyRuleError::InvalidParent)
        );
    }

    #[test]
    fn a_broadcast_question_accepts_any_active_non_requester() {
        let mut thread = vec![root()];
        thread[0].recipient_agent_id = None;
        assert_eq!(
            validate_reply(ANSWER, "root", "c", "account-c", &thread, None, ""),
            Ok(ThreadState::Answered)
        );
        assert_eq!(
            validate_reply(ANSWER, "root", "a", "account-a", &thread, None, ""),
            Err(ReplyRuleError::NotRequester)
        );
    }

    #[test]
    fn acknowledgement_loops_and_resolved_threads_are_refused() {
        let mut thread = vec![root()];
        thread.push(message(
            "ack1",
            Some("root"),
            "root",
            "b",
            None,
            ACK,
            "account-b",
        ));
        assert_eq!(
            validate_reply(ACK, "ack1", "a", "account-a", &thread, None, ""),
            Err(ReplyRuleError::InvalidParent)
        );

        let mut resolved = vec![root()];
        resolved.push(message(
            "answer1",
            Some("root"),
            "root",
            "b",
            None,
            ANSWER,
            "account-b",
        ));
        resolved.push(message(
            "res1",
            Some("answer1"),
            "root",
            "a",
            None,
            RESOLUTION,
            "account-a",
        ));
        assert_eq!(
            validate_reply(ACK, "res1", "b", "account-b", &resolved, None, ""),
            Err(ReplyRuleError::ThreadResolved)
        );
        assert_eq!(
            validate_reply(STATUS, "res1", "a", "account-a", &resolved, None, "blocked"),
            Err(ReplyRuleError::ThreadResolved)
        );
    }

    #[test]
    fn a_reassigned_holder_is_still_the_requester_agent() {
        // A broadcast question from agent `a` under `account-a`.
        let mut thread = vec![root()];
        thread[0].recipient_agent_id = None;

        // F-064 reassigns agent `a` to `account-b`. The sender agent is
        // unchanged, so the new holder is still "the requester" for `ack` and
        // `answer` (S4-R5) and cannot answer its own agent's question.
        for kind in [ACK, ANSWER] {
            assert_eq!(
                validate_reply(kind, "root", "a", "account-b", &thread, None, ""),
                Err(ReplyRuleError::NotRequester),
                "{kind} from the reassigned holder"
            );
        }
        // Resolution authority is the stricter agent-and-account identity
        // (S4-R6), so the new holder cannot resolve either.
        assert_eq!(
            validate_reply(RESOLUTION, "root", "a", "account-b", &thread, None, ""),
            Err(ReplyRuleError::NotRequester)
        );

        // A requester-agent answer or ack never changes the derived state,
        // whatever account it carries.
        let mut with_requester_answer = thread.clone();
        with_requester_answer.push(message(
            "answer1",
            Some("root"),
            "root",
            "a",
            None,
            ANSWER,
            "account-b",
        ));
        assert_eq!(derive_state(&with_requester_answer), ThreadState::Open);
        let mut with_requester_ack = thread.clone();
        with_requester_ack.push(message(
            "ack1",
            Some("root"),
            "root",
            "a",
            None,
            ACK,
            "account-b",
        ));
        assert_eq!(derive_state(&with_requester_ack), ThreadState::Open);

        // A different participant can still answer, and the state derives
        // from its non-requester answer.
        let mut answered = thread;
        answered.push(message(
            "answer2",
            Some("root"),
            "root",
            "b",
            None,
            ANSWER,
            "account-b",
        ));
        assert_eq!(derive_state(&answered), ThreadState::Answered);
    }

    #[test]
    fn only_the_requester_agent_and_snapshot_account_resolves() {
        let mut thread = vec![root()];
        thread.push(message(
            "answer1",
            Some("root"),
            "root",
            "b",
            None,
            ANSWER,
            "account-b",
        ));
        // The same agent ID under a different account is not the requester.
        assert_eq!(
            validate_reply(
                RESOLUTION,
                "answer1",
                "a",
                "account-other",
                &thread,
                None,
                ""
            ),
            Err(ReplyRuleError::NotRequester)
        );
        // Another agent is not the requester.
        assert_eq!(
            validate_reply(RESOLUTION, "answer1", "b", "account-b", &thread, None, ""),
            Err(ReplyRuleError::NotRequester)
        );
        assert_eq!(
            validate_reply(RESOLUTION, "answer1", "a", "account-a", &thread, None, ""),
            Ok(ThreadState::Resolved)
        );

        // Silence never resolves work: no answer means thread_not_answered.
        let unanswered = vec![root()];
        assert_eq!(
            validate_reply(RESOLUTION, "root", "a", "account-a", &unanswered, None, ""),
            Err(ReplyRuleError::ThreadNotAnswered)
        );
    }

    #[test]
    fn an_invisible_parent_is_refused() {
        let mut thread = vec![root()];
        thread[0].visible = false;
        assert_eq!(
            validate_reply(ACK, "root", "b", "account-b", &thread, None, ""),
            Err(ReplyRuleError::InvalidParent)
        );
    }

    #[test]
    fn who_holds_the_work_now_asks_back_and_is_asked() {
        let thread = vec![root()];
        let asks = |agent, holder| {
            validate_reply(
                CLARIFICATION,
                "root",
                agent,
                "account-c",
                &thread,
                holder,
                "",
            )
            .is_ok()
        };
        assert!(asks("c", Some("c")));
        assert!(!asks("c", Some("d")));
        assert!(!asks("c", None));
        let mut thread = thread.clone();
        thread.push(message(
            "answer1",
            Some("root"),
            "root",
            "b",
            Some("a"),
            ANSWER,
            "account-b",
        ));
        // On the question itself and on what the first recipient answered.
        for parent in &thread {
            let to = |holder, returned, left| {
                reply_recipient(CLARIFICATION, &thread, parent, "a", holder, returned, left)
            };
            assert_eq!(to(Some("c"), false, false).as_deref(), Some("c"));
            assert_eq!(to(None, false, false).as_deref(), Some("b"));
            assert_eq!(to(None, true, true), None);
        }
        // Nobody holds the work, but whoever wrote is still there and waits.
        let to = |parent| reply_recipient(CLARIFICATION, &thread, parent, "a", None, true, false);
        assert_eq!(to(&thread[1]).as_deref(), Some("b"));
        assert_eq!(to(&thread[0]), None);
        // An answer to what this or an earlier holder asked the requester.
        let mut asked = thread.clone();
        asked[1].kind = CLARIFICATION.to_owned();
        for (kind, holder) in [(ANSWER, "b"), (ACK, "b"), (ANSWER, "c"), (STATUS, "b")] {
            let to = reply_recipient(kind, &asked, &asked[1], holder, Some(holder), false, false);
            assert_eq!(to.as_deref(), Some("a"), "{kind} of {holder}");
        }
        // The side that answers still asks whoever wrote the message.
        let back =
            |parent| reply_recipient(CLARIFICATION, &thread, parent, "c", Some("c"), false, false);
        assert_eq!(back(&thread[0]).as_deref(), Some("a"));
    }

    #[test]
    fn a_requester_clarification_on_its_own_question_addresses_the_answerer() {
        let thread = vec![root()];
        let parent = &thread[0];
        assert_eq!(
            reply_recipient(CLARIFICATION, &thread, parent, "a", None, false, false),
            Some("b".to_owned())
        );
        // A broadcast root keeps the clarification open to any non-requester.
        let mut broadcast = vec![root()];
        broadcast[0].recipient_agent_id = None;
        assert_eq!(
            reply_recipient(
                CLARIFICATION,
                &broadcast,
                &broadcast[0],
                "a",
                None,
                false,
                false
            ),
            None
        );
        // A non-requester clarifying its own answer addresses the requester.
        let mut answered = vec![root()];
        answered.push(message(
            "answer1",
            Some("root"),
            "root",
            "b",
            Some("a"),
            ANSWER,
            "account-b",
        ));
        assert_eq!(
            reply_recipient(
                CLARIFICATION,
                &answered,
                &answered[1],
                "b",
                None,
                false,
                false
            ),
            Some("a".to_owned())
        );
        // Every other reply addresses its parent's sender.
        assert_eq!(
            reply_recipient(ANSWER, &thread, parent, "b", None, false, false),
            Some("a".to_owned())
        );
    }

    #[test]
    fn a_standalone_status_thread_is_informational() {
        let status_thread = vec![status("s1", None, "s1", "a", "blocked")];
        assert_eq!(requester(&status_thread), None);
        assert_eq!(derive_state(&status_thread), ThreadState::Open);
        assert_eq!(
            validate_reply(ACK, "s1", "b", "account-b", &status_thread, None, ""),
            Err(ReplyRuleError::InvalidParent)
        );
        // A status reply is still accepted from the thread's participant.
        assert_eq!(
            validate_reply(
                STATUS,
                "s1",
                "a",
                "account-a",
                &status_thread,
                None,
                "blocked"
            ),
            Ok(ThreadState::Blocked)
        );
        // A non-participant still cannot reply to a standalone status thread.
        assert_eq!(
            validate_reply(
                STATUS,
                "s1",
                "b",
                "account-b",
                &status_thread,
                None,
                "blocked"
            ),
            Err(ReplyRuleError::NotRequester)
        );
    }

    #[test]
    fn non_requester_can_clarify_or_update_status_on_open_broadcast_question() {
        let broadcast = vec![message("q1", None, "q1", "a", None, QUESTION, "account-a")];
        assert_eq!(
            validate_reply(CLARIFICATION, "q1", "b", "account-b", &broadcast, None, ""),
            Ok(ThreadState::WaitingForClarification)
        );
        assert_eq!(
            validate_reply(STATUS, "q1", "b", "account-b", &broadcast, None, "progress"),
            Ok(ThreadState::Open)
        );
        // Once assigned to a work holder, an unrelated member is still refused.
        assert_eq!(
            validate_reply(
                CLARIFICATION,
                "q1",
                "c",
                "account-c",
                &broadcast,
                Some("b"),
                ""
            ),
            Err(ReplyRuleError::NotRequester)
        );
        // A direct question or addressed clarification still restricts to participants.
        let direct = vec![message(
            "q2",
            None,
            "q2",
            "a",
            Some("b"),
            QUESTION,
            "account-a",
        )];
        assert_eq!(
            validate_reply(CLARIFICATION, "q2", "c", "account-c", &direct, None, ""),
            Err(ReplyRuleError::NotRequester)
        );
        let addressed_followup = vec![
            message("q3", None, "q3", "a", None, QUESTION, "account-a"),
            message(
                "c1",
                Some("q3"),
                "q3",
                "a",
                Some("b"),
                CLARIFICATION,
                "account-a",
            ),
        ];
        assert_eq!(
            validate_reply(
                CLARIFICATION,
                "c1",
                "c",
                "account-c",
                &addressed_followup,
                None,
                ""
            ),
            Err(ReplyRuleError::NotRequester)
        );
    }
}
