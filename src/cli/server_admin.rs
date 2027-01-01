//! `postquay server ...`: commands for the person running the server.
//!
//! They open the server's own database, so being able to read that file is the
//! permission. The server may be running at the same time: each command is one
//! short transaction and SQLite makes the two take turns.

use super::*;
use crate::server::approvals;
use crate::server::config::{self, ValidatedConfig};
use crate::server::context::{MembershipState, OrgKind, OrgRole};
use crate::server::error::AuthError;
use crate::server::people::{self, InvitePurpose, NewPerson, Person, Returning, SetupInput};
use crate::server::{action_approvals, web::passwords};
use crate::server::{db, fs, migrate};
use rusqlite::{Connection, TransactionBehavior};
use std::time::SystemTime;
use zeroize::Zeroizing;

const DAY_SECONDS: u64 = 86_400;

pub(super) struct ServerOptions {
    pub config: Option<String>,
    pub json: bool,
    pub organisation: Option<String>,
    pub command: ServerCommand,
}

pub(super) enum ServerCommand {
    Setup {
        name: Option<String>,
        origin: Option<String>,
    },
    Invite {
        name: String,
        admin: bool,
        returning: Returning,
    },
    Reset {
        name: String,
    },
    People,
    Remove {
        name: String,
    },
    KeyCreate {
        user: String,
        label: String,
        days: u64,
    },
    KeyList,
    KeyRevoke {
        key_id: String,
    },
    Approve {
        approval_id: String,
        operator: Option<String>,
        reject: bool,
        password_stdin: bool,
    },
}

pub(super) fn route_server(args: &[String]) -> Route {
    let unsupported = || Route::Failure(ErrorBody::unsupported());
    let Some(command) = args.first() else {
        return Route::Failure(ErrorBody::missing_command());
    };
    let (command, rest) = if command == "key" {
        let Some(action) = args.get(1) else {
            return Route::Failure(ErrorBody::missing_command());
        };
        (format!("key {action}"), &args[2..])
    } else {
        (command.clone(), &args[1..])
    };
    let (extra_values, extra_switches): (&[&str], &[&str]) = match command.as_str() {
        "setup" => (&["name", "address"], &[]),
        "invite" => (&[], &["admin", "restore", "new"]),
        "key create" => (&["user", "label", "expires"], &[]),
        "approve" => (&["operator"], &["reject", "password-stdin"]),
        "reset" | "people" | "remove" | "key list" | "key revoke" => (&[], &[]),
        _ => return unsupported(),
    };
    // An approval names its own organisation.
    let organisation: &[&str] = match command.as_str() {
        "approve" => &[],
        _ => &["organisation"],
    };
    let value_flags = [&["config"], organisation, extra_values].concat();
    let switch_flags = [&["json"], extra_switches].concat();
    let Ok((positionals, mut values, switches)) =
        parse_command_args(rest, &value_flags, &switch_flags)
    else {
        return unsupported();
    };
    let one = || {
        positionals
            .first()
            .cloned()
            .filter(|_| positionals.len() == 1)
    };
    let none = positionals.is_empty();
    let command = match command.as_str() {
        "setup" if none => ServerCommand::Setup {
            name: values.remove("name"),
            origin: values.remove("address"),
        },
        "people" if none => ServerCommand::People,
        "key list" if none => ServerCommand::KeyList,
        "key create" if none => {
            let (Some(user), Some(days)) = (
                values.remove("user"),
                values
                    .get("expires")
                    .map_or(Some(90), |value| value.strip_suffix('d')?.parse().ok()),
            ) else {
                return unsupported();
            };
            ServerCommand::KeyCreate {
                user,
                label: values
                    .remove("label")
                    .unwrap_or_else(|| "script".to_owned()),
                days,
            }
        }
        name => match (name, one()) {
            ("invite", Some(name)) => ServerCommand::Invite {
                name,
                admin: switches.contains("admin"),
                returning: match (switches.contains("restore"), switches.contains("new")) {
                    (false, false) => Returning::Ask,
                    (true, false) => Returning::Restore,
                    (false, true) => Returning::New,
                    (true, true) => return unsupported(),
                },
            },
            ("reset", Some(name)) => ServerCommand::Reset { name },
            ("remove", Some(name)) => ServerCommand::Remove { name },
            ("key revoke", Some(key_id)) => ServerCommand::KeyRevoke { key_id },
            ("approve", Some(approval_id)) => ServerCommand::Approve {
                approval_id,
                operator: values.remove("operator"),
                reject: switches.contains("reject"),
                password_stdin: switches.contains("password-stdin"),
            },
            _ => return unsupported(),
        },
    };
    Route::Server(ServerOptions {
        config: values.remove("config"),
        json: switches.contains("json"),
        organisation: values.remove("organisation"),
        command,
    })
}

fn server_error(error: AuthError) -> ExitCode {
    let description = match error {
        AuthError::MemberRemoved => {
            "Someone with that name was removed. Add --restore to bring them back with their history, or --new for a different person."
        }
        _ => error.description(),
    };
    failure(ErrorBody::new(error.code(), error.retryable(), description))
}

fn unavailable(description: &'static str) -> ExitCode {
    failure(ErrorBody::new("server_unavailable", false, description))
}

fn not_set_up() -> ExitCode {
    server_error(AuthError::NotSetUp)
}

/// Open the server database, creating it for a first `server setup`.
fn open(config: &ValidatedConfig, setting_up: bool) -> Result<Connection, ExitCode> {
    let refused =
        |error: fs::FsError| failure(ErrorBody::new(error.code(), false, error.description()));
    let path = config.data_dir.join(fs::DATABASE_FILE);
    let is_new = !path.exists();
    if is_new && !setting_up {
        return Err(not_set_up());
    }
    fs::prepare_data_dir(&config.data_dir).map_err(refused)?;
    // Creating or upgrading the schema belongs to one process at a time.
    let _lock = if is_new {
        Some(fs::DataDirLock::acquire(&config.data_dir).map_err(refused)?)
    } else {
        fs::DataDirLock::acquire(&config.data_dir).ok()
    };
    fs::verify_database_path(&path).map_err(refused)?;
    let mut connection = db::open_plain(&path)
        .map_err(|_| unavailable("The server database could not be opened."))?;
    if _lock.is_some() {
        migrate::run(&mut connection)
            .map_err(|error| failure(ErrorBody::new(error.code(), false, error.description())))?;
        fs::secure_database(&path).map_err(refused)?;
        db::enable_wal(&connection)
            .map_err(|_| unavailable("The server database could not be opened."))?;
    } else if !migrate::is_current(&connection) {
        return Err(unavailable(
            "The running server is a different version. Restart it, then try again.",
        ));
    }
    Ok(connection)
}

struct Server {
    connection: Connection,
    org_id: String,
    origin: String,
    now: SystemTime,
}

impl Server {
    fn person(&self, name: &str) -> Result<Person, ExitCode> {
        people::find_person(&self.connection, &self.org_id, name).map_err(|_| {
            failure(ErrorBody::new(
                "not_found",
                false,
                "No one person here has that name. See: postquay server people",
            ))
        })
    }

    fn write<T>(
        &mut self,
        work: impl FnOnce(&rusqlite::Transaction<'_>, &str, SystemTime) -> Result<T, AuthError>,
    ) -> Result<T, ExitCode> {
        let internal = |_| server_error(AuthError::Internal);
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(internal)?;
        let value = work(&transaction, &self.org_id, self.now).map_err(server_error)?;
        transaction.commit().map_err(internal)?;
        Ok(value)
    }

    fn link(&self, code: &str) -> String {
        format!("{}/join/{code}", self.origin)
    }

    /// Make a join link, adding the person when they are new. It always says
    /// which of the two happened, and never guesses between two people.
    fn invite(
        &mut self,
        name: &str,
        admin: bool,
        returning: Returning,
    ) -> Result<(String, Value), ExitCode> {
        let refuse = |code: &'static str, description: String| {
            Err(failure(ErrorBody::new(code, false, description)))
        };
        let mut found = people::find_people(&self.connection, &self.org_id, name)
            .map_err(server_error)?
            .into_iter()
            .filter(|person| {
                returning != Returning::New && person.state != MembershipState::Removed
            })
            .collect::<Vec<_>>();
        if found.len() > 1 {
            let handles: Vec<_> = found.iter().map(|person| person.handle.as_str()).collect();
            return refuse(
                "member_exists",
                format!(
                    "Several people have that name. Use one of these instead: {}",
                    handles.join(", ")
                ),
            );
        }
        let existing = found.pop();
        if let Some(person) = &existing {
            if person.state != MembershipState::Active {
                return refuse(
                    "account_disabled",
                    format!(
                        "{} is turned off. An administrator can turn them on in the web app.",
                        person.name
                    ),
                );
            }
            if admin && person.role != OrgRole::Admin {
                return refuse(
                    "member_exists",
                    format!(
                        "{} is already a member. An administrator can change their role in the web app.",
                        person.name
                    ),
                );
            }
        } else if returning == Returning::Restore
            && people::find_people(&self.connection, &self.org_id, name)
                .map_err(server_error)?
                .is_empty()
        {
            return refuse(
                "not_found",
                "Nobody with that name was removed. See: postquay server people".to_owned(),
            );
        } else if returning == Returning::Ask
            && people::earlier_people(&self.connection, &self.org_id).map_err(server_error)? > 0
        {
            return refuse(
                "account_not_found",
                "Nobody here has that name, but some people joined before keys replaced OpenID. Find them with postquay server people and use the first column. For someone new, add --new."
                    .to_owned(),
            );
        }
        let is_new = existing.is_none();
        let (code, person_name) = self.write(|transaction, org_id, now| {
            let (account_id, person_name) = match &existing {
                Some(person) => (person.account_id.clone(), person.name.clone()),
                None => (
                    people::add_person(
                        transaction,
                        org_id,
                        &NewPerson {
                            name,
                            role: if admin {
                                OrgRole::Admin
                            } else {
                                OrgRole::Member
                            },
                            kind: OrgKind::Human,
                            returning,
                        },
                        None,
                        "member_add",
                        &crate::server::events::rfc3339_utc(now),
                    )?,
                    name.trim().to_owned(),
                ),
            };
            let code = people::create_invite(
                transaction,
                org_id,
                &account_id,
                InvitePurpose::Person,
                None,
                now,
            )?;
            Ok((code, person_name))
        })?;
        let link = self.link(&code);
        let what = match (is_new, returning) {
            (true, Returning::Restore) => format!("{person_name} is back."),
            (true, _) => format!("Added {person_name}."),
            (false, _) => {
                format!("{person_name} is already a member. This is a new link for them.")
            }
        };
        Ok((
            format!("{what}\nSend them this link. It works once and lasts 7 days.\n\n  {link}"),
            json!({ "name": person_name, "added": is_new, "link": link }),
        ))
    }
}

pub(super) fn server(options: ServerOptions) -> ExitCode {
    run(options).unwrap_or_else(|code| code)
}

fn run(options: ServerOptions) -> Result<ExitCode, ExitCode> {
    let config = config::load_or_default(options.config.as_deref().map(std::path::Path::new))
        .map_err(|error| failure(ErrorBody::new(error.code(), false, error.description())))?;
    let mut connection = open(
        &config,
        matches!(options.command, ServerCommand::Setup { .. }),
    )?;
    let json = options.json;
    let print = |human: String, data: Value| {
        if json {
            let service = json!({"service": "server"});
            super::print_json(&Envelope::success(domain::request_id(), service, data));
        } else {
            println!(
                "{}",
                crate::terminal_text::sanitize_lines(&human, usize::MAX).0
            );
        }
        Ok(ExitCode::SUCCESS)
    };

    if let ServerCommand::Setup { name, origin } = &options.command {
        if !people::needs_setup(&connection).map_err(server_error)? {
            return Err(server_error(AuthError::AlreadySetUp));
        }
        let organisation = answer(
            json,
            options.organisation,
            "What is your organisation called?",
        )?;
        let person = answer(json, name.clone(), "What is your name?")?;
        let origin = match (&config.public_origin, origin) {
            (Some(kept), Some(asked))
                if client::validate_origin(kept).ok() != client::validate_origin(asked).ok() =>
            {
                return Err(failure(ErrorBody::new(
                    "invalid_request",
                    false,
                    format!(
                        "The configuration already sets the address: public_origin is {kept}. Change it there, or leave --address out."
                    ),
                )));
            }
            (Some(origin), _) => origin.clone(),
            (None, Some(origin)) => origin.clone(),
            (None, None) => answer(
                json,
                None,
                "What address will people use? For example https://chat.example.com",
            )?,
        };
        let origin =
            client::validate_origin(&origin).map_err(|error| failure(error.to_error_body()))?;
        let outcome = people::setup(
            &mut connection,
            &SetupInput {
                organisation: organisation.clone(),
                person: person.clone(),
                public_origin: Some(origin.clone()),
            },
            SystemTime::now(),
        )
        .map_err(server_error)?;
        let link = format!("{origin}/join/{}", outcome.code.as_str());
        return print(
            format!(
                "{organisation} is ready, and {person} is its administrator.\n\n\
                 Open this link to choose how you sign in and connect a computer:\n\n  {link}\n\n\
                 It works once and lasts 7 days."
            ),
            json!({
                "organisation_id": outcome.org_id,
                "account_id": outcome.account_id,
                "link": link,
            }),
        );
    }

    // An approval names its own organisation.
    if let ServerCommand::Approve {
        approval_id,
        operator,
        reject,
        password_stdin,
    } = &options.command
    {
        // A pasted link works as well as the bare ID.
        let approval_id = approval_id
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or_default()
            .to_owned();
        if let Some(request) =
            action_approvals::lookup(&connection, &approval_id).map_err(server_error)?
        {
            let operator = operator.as_deref().ok_or_else(|| {
                failure(ErrorBody::new(
                    "passkey_required",
                    false,
                    "Name the operator with --operator to verify their password.",
                ))
            })?;
            let result = if *reject {
                action_approvals::Decision::Rejected
            } else {
                action_approvals::Decision::Approved
            };
            let decision = decide_with_password(
                &mut connection,
                &config.data_dir,
                &request,
                operator,
                result,
                *password_stdin,
            )?;
            return print(format!("Action request {}.", result.label()), decision);
        }
        if operator.is_some() || *reject || *password_stdin {
            return Err(server_error(AuthError::NotFound));
        }
        let view = approvals::approve(&mut connection, &approval_id, None, SystemTime::now())
            .map_err(server_error)?;
        return print(
            format!(
                "Approved: {} on channel {}, asked for by {}. They can repeat the command now.",
                view.action.replace('_', " "),
                view.summary
                    .get("channel")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                view.person
            ),
            json!({ "approval_id": view.approval_id, "action": view.action, "approved": true }),
        );
    }

    let org_id = organisation(&connection, options.organisation.as_deref())?;
    let origin = config
        .public_origin
        .clone()
        .or(people::public_origin(&connection).map_err(server_error)?)
        .unwrap_or_else(|| format!("http://{}", config.listen));
    let mut server = Server {
        connection,
        org_id,
        origin,
        now: SystemTime::now(),
    };

    match options.command {
        ServerCommand::Setup { .. } | ServerCommand::Approve { .. } => {
            unreachable!("handled above")
        }
        ServerCommand::Invite {
            name,
            admin,
            returning,
        } => server
            .invite(&name, admin, returning)
            .and_then(|(human, data)| print(human, data)),
        ServerCommand::Reset { name } => {
            let person = server.person(&name)?;
            let code = server.write(|transaction, org_id, now| {
                people::create_invite(
                    transaction,
                    org_id,
                    &person.account_id,
                    InvitePurpose::Passkey,
                    None,
                    now,
                )
            })?;
            let link = server.link(&code);
            print(
                format!(
                    "{} can choose a new password or passkey with this link. It works once and lasts 1 day.\n\n  {link}",
                    person.name
                ),
                json!({ "name": person.name, "link": link }),
            )
        }
        ServerCommand::People => {
            let people =
                people::list_people(&server.connection, &server.org_id).map_err(server_error)?;
            let rows: Vec<String> = people
                .iter()
                .map(|person| {
                    format!(
                        "{:<24} {:<24} {:<8} {}",
                        person.handle,
                        person.name,
                        person.role.as_str(),
                        person.state.as_str()
                    )
                })
                .collect();
            print(
                rows.join("\n"),
                json!({ "people": people.iter().map(|person| json!({
                    "account_id": person.account_id,
                    "handle": person.handle,
                    "name": person.name,
                    "role": person.role.as_str(),
                    "state": person.state.as_str(),
                })).collect::<Vec<_>>() }),
            )
        }
        ServerCommand::Remove { name } => {
            let person = server.person(&name)?;
            server.write(|transaction, org_id, now| {
                crate::server::tenancy::remove_member(
                    transaction,
                    org_id,
                    &person.account_id,
                    None,
                    &crate::server::events::rfc3339_utc(now),
                )
            })?;
            print(
                format!(
                    "{} was removed. Their computers and keys stopped working.",
                    person.name
                ),
                json!({ "name": person.name, "removed": true }),
            )
        }
        ServerCommand::KeyCreate { user, label, days } => {
            let person = server.person(&user)?;
            let (key, secret) = server.write(|transaction, org_id, now| {
                people::create_key(
                    transaction,
                    org_id,
                    &person.account_id,
                    &label,
                    Duration::from_secs(days.saturating_mul(DAY_SECONDS)),
                    None,
                    now,
                )
            })?;
            print(
                format!(
                    "Key for {}. It is shown only now and expires on {}.\n\n  {}",
                    person.name,
                    &key.expires_at[..10],
                    secret.as_str()
                ),
                json!({
                    "key_id": key.key_id,
                    "key": secret.as_str(),
                    "expires_at": key.expires_at,
                }),
            )
        }
        ServerCommand::KeyList => {
            let keys =
                people::list_keys(&server.connection, &server.org_id).map_err(server_error)?;
            let rows: Vec<String> = keys
                .iter()
                .map(|key| {
                    let state = match (&key.revoked_at, &key.last_used_at) {
                        (Some(_), _) => "revoked".to_owned(),
                        (None, Some(used)) => format!("last used {}", &used[..10]),
                        (None, None) => "never used".to_owned(),
                    };
                    format!(
                        "{}  {:<20} {:<20} expires {}  {state}",
                        key.key_id,
                        key.name,
                        key.label,
                        &key.expires_at[..10]
                    )
                })
                .collect();
            print(
                if rows.is_empty() {
                    "No script keys.".to_owned()
                } else {
                    rows.join("\n")
                },
                json!({ "keys": keys.iter().map(|key| json!({
                    "key_id": key.key_id,
                    "name": key.name,
                    "label": key.label,
                    "created_at": key.created_at,
                    "expires_at": key.expires_at,
                    "last_used_at": key.last_used_at,
                    "revoked_at": key.revoked_at,
                })).collect::<Vec<_>>() }),
            )
        }
        ServerCommand::KeyRevoke { key_id } => {
            server.write(|transaction, org_id, now| {
                people::revoke_key(transaction, org_id, &key_id, None, now)
            })?;
            print(
                "The key stopped working.".to_owned(),
                json!({ "revoked": true }),
            )
        }
    }
}

fn decide_with_password(
    connection: &mut Connection,
    directory: &std::path::Path,
    request: &action_approvals::Request,
    operator: &str,
    result: action_approvals::Decision,
    from_stdin: bool,
) -> Result<Value, ExitCode> {
    let available =
        passwords::find(connection, operator, Some(&request.org_id)).map_err(server_error)?;
    let password = action_password(from_stdin)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| server_error(AuthError::Internal))?;
    let mut checked = runtime
        .block_on(passwords::Gate::default().check(
            operator,
            available,
            password,
            SystemTime::now(),
            || false,
        ))
        .map_err(server_error)?;
    if checked.len() != 1 {
        return Err(server_error(AuthError::WrongPassword));
    }
    let verified = checked
        .pop()
        .ok_or_else(|| server_error(AuthError::WrongPassword))?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| server_error(AuthError::Internal))?;
    if !passwords::is_current(&tx, &verified).map_err(server_error)? {
        return Err(server_error(AuthError::WrongPassword));
    }
    let result = action_approvals::decide(
        &tx,
        request,
        &verified.account_id,
        result,
        action_approvals::Method::Password,
        directory,
        SystemTime::now(),
    )
    .map_err(server_error)?;
    tx.commit().map_err(|_| server_error(AuthError::Internal))?;
    Ok(result)
}

fn action_password(from_stdin: bool) -> Result<Zeroizing<String>, ExitCode> {
    const LIMIT: usize = 1024;
    if from_stdin {
        let mut password = Zeroizing::new(String::new());
        io::stdin()
            .take((LIMIT + 2) as u64)
            .read_to_string(&mut password)
            .map_err(|_| server_error(AuthError::InvalidPayload))?;
        if password.ends_with('\n') {
            password.pop();
            if password.ends_with('\r') {
                password.pop();
            }
        }
        if password.len() > LIMIT || password.contains(['\r', '\n']) {
            return Err(server_error(AuthError::InvalidPayload));
        }
        return Ok(password);
    }
    if !io::stdin().is_terminal() {
        return Err(failure(ErrorBody::new(
            "passkey_required",
            false,
            "Use a terminal to enter the password or pass --password-stdin.",
        )));
    }
    let password = console::read_password(LIMIT);
    eprintln!();
    password.map_err(|_| server_error(AuthError::InvalidPayload))
}

fn answer(json: bool, given: Option<String>, question: &str) -> Result<String, ExitCode> {
    if let Some(value) = given {
        return Ok(value);
    }
    let refused = || {
        failure(ErrorBody::new(
            "confirmation_required",
            false,
            "Without a terminal or with --json, pass --organisation, --name and --address.",
        ))
    };
    if json || !io::stdin().is_terminal() {
        return Err(refused());
    }
    loop {
        eprintln!("{question}");
        eprint!("> ");
        io::stderr().flush().map_err(|_| refused())?;
        let mut line = String::new();
        if io::stdin().read_line(&mut line).map_err(|_| refused())? == 0 {
            return Err(refused());
        }
        if !line.trim().is_empty() {
            return Ok(line.trim().to_owned());
        }
    }
}

fn organisation(connection: &Connection, wanted: Option<&str>) -> Result<String, ExitCode> {
    let internal = |_| server_error(AuthError::Internal);
    let mut statement = connection
        .prepare("SELECT org_id, name FROM organisations ORDER BY name")
        .map_err(internal)?;
    let rows: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(internal)?
        .collect::<Result<_, _>>()
        .map_err(internal)?;
    if rows.is_empty() {
        return Err(not_set_up());
    }
    let mut matches = rows
        .iter()
        .filter(|(id, name)| wanted.is_none_or(|wanted| wanted == id || wanted == name));
    match (matches.next(), matches.next()) {
        (Some((org_id, _)), None) => Ok(org_id.clone()),
        _ => Err(failure(ErrorBody::new(
            "organisation_required",
            false,
            "Choose one organisation with --organisation NAME.",
        ))),
    }
}
