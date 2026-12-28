//! Passwords for the web app.
//!
//! A password is kept only as an Argon2id hash with its own salt. Working one
//! out is slow on purpose and takes 19 MB, so it runs away from the writer and
//! at most two at a time. Guessing is limited for each source address and, more
//! slowly, for each person, whichever addresses the guesses come from.

use super::super::limiter::Limiter;
use crate::server::error::AuthError;
use crate::server::events::rfc3339_utc;
use crate::server::people;
use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use rusqlite::{Connection, params};
use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

const MIN_CHARACTERS: usize = 12;
const MAX_BYTES: usize = 1024;
const MIN_DIFFERENT: usize = 5;
const AT_ONCE: usize = 2;
const PERSON_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Checked in one request, slowly, so there is an end to it. More people than
/// this with one display name must type their short name.
const MAX_CANDIDATES: i64 = 16;

/// Words that make a long password easy to guess when little else is in it.
const COMMON: &[&str] = &[
    "password",
    "passw0rd",
    "postquay",
    "qwertyuiop",
    "qwerty",
    "asdfghjkl",
    "letmein",
    "welcome",
    "iloveyou",
    "administrator",
    "admin",
    "changeme",
    "abcdefghijkl",
    "abcdef",
    "1234567890",
    "0987654321",
    "123456",
];
/// What must remain once the common words and the person's own names are gone.
const MIN_REMAINING: usize = 6;

/// One saved password that a typed name could mean.
#[derive(Clone)]
pub struct Saved {
    pub org_id: String,
    pub org_name: String,
    pub account_id: String,
    pub hash: String,
    pub changed_at: String,
}

impl Saved {
    /// The password is older than any guess that is still counted.
    fn settled(&self, now: SystemTime) -> bool {
        self.changed_at < rfc3339_utc(now - PERSON_WINDOW)
    }
}

/// Shared by every request that checks or makes a hash.
pub struct Gate {
    permits: Arc<Semaphore>,
    people: Limiter<String>,
    /// Names nobody has. Apart from the people, so that inventing many of them
    /// never makes the gate forget the guesses at a real one.
    names: Limiter<String>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(AT_ONCE)),
            people: Limiter::new(PERSON_WINDOW),
            names: Limiter::new(PERSON_WINDOW),
        }
    }
}

/// The same typed password gives the same bytes on every keyboard and system.
fn normal(password: &str) -> Zeroizing<String> {
    Zeroizing::new(password.nfkc().collect())
}

/// Refuse a password that is short, or long only because it repeats itself, a
/// common word or the person's own name. There are no rules about symbols.
pub fn check_new(password: &str, names: &[&str]) -> Result<(), AuthError> {
    let password = normal(password);
    let different: BTreeSet<char> = password.chars().collect();
    if password.chars().count() < MIN_CHARACTERS
        || password.len() > MAX_BYTES
        || different.len() < MIN_DIFFERENT
    {
        return Err(AuthError::WeakPassword);
    }
    // Letters and digits only, so "sam.lee" and "SamLee" are the same name.
    let plain = |text: &str| -> Zeroizing<String> {
        Zeroizing::new(
            text.to_lowercase()
                .chars()
                .filter(|character| character.is_alphanumeric())
                .collect(),
        )
    };
    let whole = plain(&password);
    let mut rest = whole.clone();
    let words = names.iter().flat_map(|name| name.split_whitespace());
    let words = COMMON.iter().chain(names).copied().chain(words);
    for word in words.map(plain).filter(|word| word.chars().count() >= 3) {
        rest = Zeroizing::new(rest.replace(word.as_str(), ""));
    }
    if rest != whole && rest.chars().count() < MIN_REMAINING {
        return Err(AuthError::WeakPassword);
    }
    Ok(())
}

fn hash_now(password: &str) -> Result<String, AuthError> {
    Argon2::default()
        .hash_password(normal(password).as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|_| AuthError::Internal)
}

fn matches_now(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|hash| {
        Argon2::default()
            .verify_password(normal(password).as_bytes(), &hash)
            .is_ok()
    })
}

/// Checked when no such person exists, so the answer takes as long either way.
fn nobody() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| hash_now("nobody has this password").unwrap_or_default())
}

/// One person in one organisation, as the guess limit counts them.
fn key(org_id: &str, account_id: &str) -> String {
    format!("{org_id}:{account_id}")
}

impl Gate {
    /// The person has a new password, so guesses at the old one do not count.
    pub fn forget(&self, org_id: &str, account_id: &str) {
        self.people.forget(&key(org_id, account_id));
    }

    /// Make the hash to save for a new password.
    pub async fn hash(&self, password: Zeroizing<String>) -> Result<String, AuthError> {
        self.in_turn(move || hash_now(&password)).await?
    }

    /// Do slow work off the request threads, no more than `AT_ONCE` at a time.
    async fn in_turn<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, AuthError> {
        let permit = self.permit().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            work()
        })
        .await
        .map_err(|_| AuthError::Internal)
    }

    /// A turn to do slow work. The work itself holds it: when a client hangs up
    /// the work carries on, and so must its turn.
    async fn permit(&self) -> Result<OwnedSemaphorePermit, AuthError> {
        Arc::clone(&self.permits)
            .acquire_owned()
            .await
            .map_err(|_| AuthError::Internal)
    }

    /// The saved entries this password opens. `typed` is the name somebody
    /// signs in with, empty for a person who is signed in already. `blocked` is
    /// asked after waiting for a turn, so many guesses sent at once cannot all
    /// pass the limit together.
    pub async fn check(
        &self,
        typed: &str,
        saved: Vec<Saved>,
        password: Zeroizing<String>,
        now: SystemTime,
        blocked: impl Fn() -> bool,
    ) -> Result<Vec<Saved>, AuthError> {
        let permit = self.permit().await?;
        if blocked() {
            return Err(AuthError::TooManyAttempts);
        }
        // Counted for everyone the name could mean, so knowing one of their
        // passwords does not help to guess another. An entry with too many
        // wrong guesses is left out, and does not keep the others from working.
        let mut paused = false;
        let mut saved = saved;
        saved.retain(|entry| {
            let blocked = self
                .people
                .is_blocked(&key(&entry.org_id, &entry.account_id));
            paused |= blocked;
            !blocked
        });
        let people: Vec<String> = saved
            .iter()
            .map(|entry| key(&entry.org_id, &entry.account_id))
            .collect();
        // Counted first: a client that hangs up cannot take its guess back.
        for person in &people {
            self.people.failed(person.clone());
        }
        // Which of the two refusals is given depends on the typed name alone.
        // Anything that depended on the people would tell which of them exist.
        let name = (!typed.is_empty()).then(|| name_key(typed));
        let too_many = name
            .as_ref()
            .map_or(paused, |name| self.names.is_blocked(name));
        if let Some(name) = &name {
            self.names.failed(name.clone());
        }
        let found: Vec<Saved> = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            if password.len() > MAX_BYTES {
                return Vec::new();
            }
            if saved.is_empty() {
                matches_now(&password, nobody());
            }
            saved
                .into_iter()
                .filter(|entry| matches_now(&password, &entry.hash))
                .collect()
        })
        .await
        .map_err(|_| AuthError::Internal)?;
        if found.is_empty() {
            return Err(if too_many {
                AuthError::TooManyAttempts
            } else {
                AuthError::WrongPassword
            });
        }
        for entry in &found {
            self.forget(&entry.org_id, &entry.account_id);
        }
        if let Some(name) = &name {
            if paused {
                self.names.refund(name);
            } else {
                self.names.forget(name);
            }
        }
        // Somebody who signs in often to one organisation repeats one password,
        // which tells them nothing new about the others. That is certain only
        // when it has not changed for as long as guesses are remembered:
        // otherwise a person could set their own password to each guess in turn.
        if found.iter().any(|entry| entry.settled(now)) {
            for person in &people {
                self.people.refund(person);
            }
        }
        Ok(found)
    }
}

/// What the guesses at a typed name are counted under, whether or not somebody
/// has it.
fn name_key(typed: &str) -> String {
    let typed: String = typed.trim().chars().take(64).collect();
    // A name without ASCII letters or digits has no short form.
    if typed
        .chars()
        .any(|character| character.is_ascii_alphanumeric())
    {
        format!("name:{}", people::handle_for(&typed))
    } else {
        format!("name:{}", typed.to_lowercase())
    }
}

/// Every saved password the typed name could mean, the owner of the short name
/// first. Names repeat, across organisations and within one: the second “Sam”
/// has the short name `sam-2` and still types “Sam”. Someone who is no longer an
/// active member is not found.
/// `org_id` limits the search to one organisation.
pub fn find(
    connection: &Connection,
    typed: &str,
    org_id: Option<&str>,
) -> Result<Vec<Saved>, AuthError> {
    let typed = typed.trim();
    let handle = people::handle_for(typed);
    let names = meant_names(connection, typed).map_err(|_| AuthError::Internal)?;
    select(
        connection,
        "(a.subject IN (?1, ?2)
          OR a.username IN (SELECT value FROM json_each(?4)))
         AND (?3 IS NULL OR p.org_id = ?3)",
        &[&typed, &handle, &org_id, &names],
        "a.subject = ?1 DESC, a.subject = ?2 DESC",
    )
}

/// The display names that `typed` means, as a JSON list. The rule is the one that
/// counts the guesses at a name.
fn meant_names(connection: &Connection, typed: &str) -> rusqlite::Result<String> {
    let wanted = name_key(typed);
    let mut names: Vec<String> = connection
        .prepare(
            "SELECT DISTINCT a.username FROM passwords p
             JOIN accounts a ON a.account_id = p.account_id
             WHERE a.username IS NOT NULL",
        )?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    names.retain(|name| name_key(name) == wanted);
    Ok(serde_json::json!(names).to_string())
}

/// The password of somebody who is already signed in.
pub fn of(
    connection: &Connection,
    org_id: &str,
    account_id: &str,
) -> Result<Option<Saved>, AuthError> {
    Ok(select(
        connection,
        "p.org_id = ?1 AND p.account_id = ?2",
        &[&org_id, &account_id],
        "a.subject",
    )?
    .pop())
}

fn select(
    connection: &Connection,
    condition: &str,
    values: &[&dyn rusqlite::ToSql],
    first: &str,
) -> Result<Vec<Saved>, AuthError> {
    let read = || -> rusqlite::Result<Vec<Saved>> {
        connection
            .prepare(&format!(
                "SELECT p.org_id, o.name, p.account_id, p.hash, p.changed_at
                 FROM passwords p
                 JOIN accounts a ON a.account_id = p.account_id
                 JOIN organisations o ON o.org_id = p.org_id
                 JOIN org_memberships m ON m.org_id = p.org_id AND m.account_id = p.account_id
                      AND m.state = 'active'
                 WHERE {condition}
                 ORDER BY {first}, o.name, p.org_id, a.subject LIMIT {MAX_CANDIDATES}"
            ))?
            .query_map(values, |row| {
                Ok(Saved {
                    org_id: row.get(0)?,
                    org_name: row.get(1)?,
                    account_id: row.get(2)?,
                    hash: row.get(3)?,
                    changed_at: row.get(4)?,
                })
            })?
            .collect()
    };
    read().map_err(|_| AuthError::Internal)
}

/// Whether this hash is still the saved one, inside the caller's transaction.
/// It may have been replaced while the slow check ran.
pub(super) fn is_current(connection: &Connection, saved: &Saved) -> Result<bool, AuthError> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM passwords
                           WHERE org_id = ?1 AND account_id = ?2 AND hash = ?3)",
            params![saved.org_id, saved.account_id, saved.hash],
            |row| row.get(0),
        )
        .map_err(|_| AuthError::Internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn saved(password: &str) -> Saved {
        Saved {
            org_id: "org".to_owned(),
            org_name: "Acme".to_owned(),
            account_id: "sam".to_owned(),
            hash: hash_now(password).expect("hash"),
            changed_at: "2026-01-01T00:00:00Z".to_owned(),
        }
    }

    /// Minutes after `saved` was last changed.
    fn at(minutes: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600 + minutes * 60)
    }

    fn typed(password: &str) -> Zeroizing<String> {
        Zeroizing::new(password.to_owned())
    }

    #[test]
    fn a_new_password_must_be_long_and_not_obvious() {
        for weak in [
            "short",
            "eleven char",
            "aaaaaaaaaaaaaaaa",
            "abababababababab",
            "password1234",
            "Password123456",
            "sam-lee-2026",
            "SamLee-2026!!",
            "lee.sam.12345",
            "postquay admin",
        ] {
            assert_eq!(
                check_new(weak, &["sam-lee", "Sam Lee"]),
                Err(AuthError::WeakPassword),
                "{weak}"
            );
        }
        assert!(
            check_new(&"long words ".repeat(100), &[]).is_err(),
            "too long"
        );
        for good in [
            "correct horse battery",
            "zu7-Kiefer-blau",
            "}~#;:/?<>[]=+",
            "пароль из трёх слов",
        ] {
            assert_eq!(check_new(good, &["sam-lee"]), Ok(()), "{good}");
        }
    }

    #[test]
    fn a_hash_is_salted_slow_and_the_same_for_every_keyboard() {
        let (one, two) = (
            hash_now("caf\u{e9} au lait 9").unwrap(),
            hash_now("caf\u{e9} au lait 9").unwrap(),
        );
        assert_ne!(one, two, "each has its own salt");
        assert!(one.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{one}");
        assert!(matches_now("cafe\u{301} au lait 9", &one));
        assert!(!matches_now("cafe au lait 9", &one));
        assert!(!matches_now("caf\u{e9} au lait 9", "not a hash"));
    }

    #[tokio::test]
    async fn guesses_at_one_person_stop_and_a_right_answer_clears_them() {
        let gate = Gate::default();
        let entry = vec![saved("correct horse battery")];
        let attempt = |password| gate.check("sam", entry.clone(), typed(password), at(0), || false);
        for _ in 0..9 {
            assert_eq!(attempt("wrong").await.err(), Some(AuthError::WrongPassword));
        }
        assert_eq!(attempt("correct horse battery").await.unwrap().len(), 1);
        for _ in 0..10 {
            assert_eq!(attempt("wrong").await.err(), Some(AuthError::WrongPassword));
        }
        assert_eq!(
            attempt("correct horse battery").await.err(),
            Some(AuthError::TooManyAttempts)
        );
    }

    /// Two people can share a display name, and one account can be in two
    /// organisations. Knowing one password must not help to guess the other.
    #[tokio::test]
    async fn one_known_password_does_not_clear_guesses_at_another() {
        let mine = Saved {
            org_id: "other".to_owned(),
            ..saved("a password I know")
        };
        let theirs = saved("correct horse battery");
        for both in [
            vec![mine.clone(), theirs.clone()],
            vec![theirs.clone(), mine.clone()],
        ] {
            let gate = Gate::default();
            for _ in 0..9 {
                let guess = gate.check("Sam", both.clone(), typed("wrong"), at(0), || false);
                assert_eq!(guess.await.err(), Some(AuthError::WrongPassword));
            }
            let known = gate.check(
                "Sam",
                both.clone(),
                typed("a password I know"),
                at(0),
                || false,
            );
            assert_eq!(known.await.unwrap().len(), 1);
            let next = gate.check("Sam", both, typed("correct horse battery"), at(0), || false);
            assert!(next.await.is_err(), "that one is closed");
            // The owner of the known password is not held up.
            let own = gate.check(
                "",
                vec![mine.clone()],
                typed("a password I know"),
                at(0),
                || false,
            );
            assert!(own.await.is_ok());
        }
    }

    #[tokio::test]
    async fn an_unknown_name_is_answered_like_a_known_one() {
        let gate = Gate::default();
        let attempt = || {
            gate.check("Nobody Here", Vec::new(), typed("anything"), at(0), || {
                false
            })
        };
        for _ in 0..10 {
            assert_eq!(attempt().await.err(), Some(AuthError::WrongPassword));
        }
        assert_eq!(attempt().await.err(), Some(AuthError::TooManyAttempts));
        let refused = gate.check("sam", Vec::new(), typed("anything"), at(0), || true);
        assert_eq!(refused.await.err(), Some(AuthError::TooManyAttempts));
    }

    /// Whatever names are tried, the answers do not depend on who exists.
    #[tokio::test]
    async fn the_answers_never_tell_whether_a_name_exists() {
        let dots = format!("{}sam", ".".repeat(64));
        for other in ["sam-2", dots.as_str(), "Sam", "sam"] {
            let mut answers = Vec::new();
            for entries in [Vec::new(), vec![saved("correct horse battery")]] {
                let gate = Gate::default();
                let mut given = Vec::new();
                for name in ["Sam"; 10].into_iter().chain([other, other]) {
                    let guess = gate.check(name, entries.clone(), typed("wrong"), at(0), || false);
                    given.push(guess.await.err());
                }
                answers.push(given);
            }
            assert_eq!(answers[0], answers[1], "{other}");
        }
    }

    /// Signing in to one organisation all day must not block the other.
    #[tokio::test]
    async fn a_password_in_daily_use_does_not_count_against_the_persons_other_one() {
        let gate = Gate::default();
        let here = saved("correct horse battery");
        let there = Saved {
            org_id: "other".to_owned(),
            ..saved("seven green bicycles")
        };
        let both = vec![here, there];
        for password in ["correct horse battery", "seven green bicycles"] {
            for _ in 0..12 {
                let found = gate.check("sam", both.clone(), typed(password), at(60), || false);
                assert_eq!(found.await.unwrap().len(), 1);
            }
        }
        // Too many guesses at one of them do not keep the other from working.
        let one = vec![both[0].clone()];
        for _ in 0..10 {
            let guess = gate.check("sam", one.clone(), typed("wrong"), at(60), || false);
            assert_eq!(guess.await.err(), Some(AuthError::WrongPassword));
        }
        let other = gate.check(
            "sam",
            both.clone(),
            typed("seven green bicycles"),
            at(60),
            || false,
        );
        assert_eq!(other.await.unwrap()[0].org_id, "other");
        let blocked = gate.check("sam", both, typed("correct horse battery"), at(60), || {
            false
        });
        assert_eq!(blocked.await.err(), Some(AuthError::TooManyAttempts));
    }

    /// As it is for a person who exists: their short and full name are one person.
    #[test]
    fn every_spelling_of_an_unknown_name_is_counted_together() {
        for typed in ["Sam Lee", " sam-lee ", "SAM_LEE", "sam.lee."] {
            assert_eq!(name_key(typed), "name:sam-lee", "{typed}");
        }
        assert_eq!(name_key("ЖЕНЯ"), name_key("женя"));
        assert_ne!(name_key("Женя"), name_key("Саша"));
    }

    /// The slow work cannot be stopped, so a client that hangs up must not free
    /// its turn for another one.
    #[tokio::test(flavor = "multi_thread")]
    async fn hanging_up_does_not_start_more_slow_work_than_allowed() {
        let gate = Arc::new(Gate::default());
        // The work ends when the test says so, however busy the computer is.
        let (finish, wait) = std::sync::mpsc::channel::<()>();
        let wait = Arc::new(std::sync::Mutex::new(wait));
        let requests: Vec<_> = (0..AT_ONCE)
            .map(|_| {
                let (gate, wait) = (Arc::clone(&gate), Arc::clone(&wait));
                let work = move || wait.lock().unwrap().recv().is_ok();
                tokio::spawn(async move { gate.in_turn(work).await })
            })
            .collect();
        while gate.permits.available_permits() > 0 {
            tokio::task::yield_now().await;
        }
        for request in requests {
            request.abort();
            let _ = request.await;
        }
        assert_eq!(
            gate.permits.available_permits(),
            0,
            "both are still working"
        );
        drop(finish);
        for _ in 0..600 {
            if gate.permits.available_permits() == AT_ONCE {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the turns never came back");
    }

    /// Names that nobody has are counted apart, or inventing enough of them
    /// would make room for more guesses at a real one.
    #[tokio::test]
    async fn invented_names_do_not_make_room_for_more_guesses() {
        let gate = Gate::default();
        let guess = gate.check("Nobody", Vec::new(), typed("anything"), at(0), || false);
        assert_eq!(guess.await.err(), Some(AuthError::WrongPassword));
        let name = "name:nobody".to_owned();
        for _ in 0..9 {
            gate.names.failed(name.clone());
        }
        assert!(gate.names.is_blocked(&name) && !gate.people.is_blocked(&name));
    }
}
