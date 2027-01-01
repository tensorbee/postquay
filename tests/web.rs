//! The web app's HTTP surface against the real `postquay serve` binary: the
//! pages, the sign-in link behind `postquay web`, and what a browser may not
//! do. Passkeys need an authenticator, so their rules are unit tests in
//! `server::web`. No real browser, keyring or user data is involved.

mod support;

use serde_json::{Value, json};
#[cfg(unix)]
use support::server::{
    OrganisationSeed, TestServer, agent, config_text, get, invite, operator, post, private_tempdir,
    wait_until_ready,
};

const ORG: &str = "00000000-0000-4000-8000-0000000000a1";

fn start() -> TestServer {
    start_with(&[OrganisationSeed {
        id: ORG,
        name: "Synthetic",
        admin: "sam",
    }])
}

fn start_with(seeds: &[OrganisationSeed]) -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    // With no public address set, a browser may use the address it reached.
    let text: String = config_text(directory.path(), "127.0.0.1:0", seeds)
        .lines()
        .filter(|line| !line.starts_with("public_origin"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&config, text).expect("write config");
    let server = TestServer::start(&config, directory);
    wait_until_ready(server.address);
    server
}

fn token(server: &TestServer, name: &str) -> String {
    let (status, body) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({
            "invite": invite(server.address, name, None),
            "device": {"hostname_label": "laptop"},
        }),
        None,
    );
    assert_eq!(status, 200, "{body}");
    body["access_token"].as_str().expect("token").to_owned()
}

/// One browser: its cookies and what it sends with a write.
struct Browser {
    origin: String,
    session: String,
    csrf: String,
}

struct Reply {
    status: u16,
    body: Value,
    cookies: Vec<String>,
}

fn send(request: ureq::Request, body: Option<Value>) -> Reply {
    let result = match body {
        Some(body) => request
            .set("content-type", "application/json")
            .send_string(&body.to_string()),
        None => request.call(),
    };
    let response = match result {
        Ok(response) | Err(ureq::Error::Status(_, response)) => response,
        Err(error) => panic!("request failed: {error}"),
    };
    Reply {
        status: response.status(),
        cookies: response
            .all("set-cookie")
            .into_iter()
            .map(str::to_owned)
            .collect(),
        body: serde_json::from_str(&response.into_string().expect("body")).unwrap_or_default(),
    }
}

/// The one-use code `postquay web` asks for.
fn link_code(server: &TestServer, token: &str) -> String {
    let (status, body) = post(server.address, "/v1/auth/web-link", &json!({}), Some(token));
    assert_eq!(status, 200, "{body}");
    let link = body["url"].as_str().expect("link");
    link.rsplit('#').next().expect("code").to_owned()
}

impl Browser {
    fn open(server: &TestServer, code: &str) -> Result<Self, Reply> {
        let origin = format!("http://{}", server.address);
        let reply = send(
            agent()
                .post(&format!("{origin}/web/api/link"))
                .set("origin", &origin),
            Some(json!({"code": code})),
        );
        if reply.status != 204 {
            return Err(reply);
        }
        let value = |name: &str| {
            reply
                .cookies
                .iter()
                .find_map(|cookie| cookie.strip_prefix(&format!("{name}=")))
                .and_then(|cookie| cookie.split(';').next())
                .unwrap_or_else(|| panic!("no {name} cookie"))
                .to_owned()
        };
        Ok(Self {
            session: value("postquay"),
            csrf: value("postquay-csrf"),
            origin,
        })
    }

    fn cookies(&self) -> String {
        format!("postquay={}; postquay-csrf={}", self.session, self.csrf)
    }

    fn get(&self, path: &str) -> Reply {
        send(
            agent()
                .get(&format!("{}{path}", self.origin))
                .set("cookie", &self.cookies()),
            None,
        )
    }

    fn post(&self, path: &str, body: Value) -> Reply {
        self.change("POST", path, body)
    }

    fn change(&self, method: &str, path: &str, body: Value) -> Reply {
        send(
            agent()
                .request(method, &format!("{}{path}", self.origin))
                .set("cookie", &self.cookies())
                .set("origin", &self.origin)
                .set("x-postquay-csrf", &self.csrf),
            Some(body),
        )
    }
}

fn code_of(reply: &Reply) -> Option<&str> {
    reply.body["error"]["code"].as_str()
}

#[test]
fn pages_are_locked_down_and_unknown_addresses_are_not_pages() {
    let server = start();
    let origin = format!("http://{}", server.address);
    let mut nonces = Vec::new();
    for path in ["/", "/people", "/channels/x", "/approve/x"] {
        let response = agent()
            .get(&format!("{origin}{path}"))
            .call()
            .expect("page");
        let policy = response
            .header("content-security-policy")
            .expect("policy")
            .to_owned();
        assert!(policy.contains("default-src 'none'"), "{policy}");
        assert!(policy.contains("frame-ancestors 'none'"), "{policy}");
        assert!(!policy.contains("unsafe-inline"), "{policy}");
        nonces.push(policy);
        let page = response.into_string().expect("page");
        assert!(!page.contains("__NONCE__"));
        assert!(!page.contains("Synthetic"), "a page names no organisation");
    }
    nonces.dedup();
    assert_eq!(nonces.len(), 4, "each response has its own nonce");
    for path in [
        "/nothing",
        "/web/nothing",
        "/web/api/nothing",
        "/v1/nothing",
    ] {
        let reply = send(agent().get(&format!("{origin}{path}")), None);
        assert_eq!(reply.status, 404, "{path}");
    }
}

#[test]
fn a_browser_link_works_once_and_only_lets_you_look() {
    let server = start();
    let code = link_code(&server, &token(&server, "sam"));
    let browser = Browser::open(&server, &code).ok().expect("sign in");
    let again = Browser::open(&server, &code).err().expect("used up");
    assert_eq!(code_of(&again), Some("invite_not_found"));

    let state = browser.get("/web/api/state");
    assert_eq!(state.body["me"]["name"].as_str(), Some("sam"));
    assert_eq!(state.body["me"]["can_change"].as_bool(), Some(false));
    assert_eq!(browser.get("/web/api/people").status, 200);

    // Any program on the computer could open this link, so it changes nothing.
    for path in [
        "/web/api/people",
        "/web/api/keys",
        "/web/api/passkeys/start",
    ] {
        let refused = browser.post(path, json!({"name": "Eve"}));
        assert_eq!(refused.status, 403, "{path} {}", refused.body);
        assert_eq!(code_of(&refused), Some("passkey_required"), "{path}");
    }
    assert_eq!(browser.post("/web/api/sign-out", json!({})).status, 204);
    assert_eq!(
        code_of(&browser.get("/web/api/people")),
        Some("sign_in_required")
    );
}

#[test]
fn another_site_cannot_act_through_a_signed_in_browser() {
    let server = start();
    let code = link_code(&server, &token(&server, "sam"));
    let browser = Browser::open(&server, &code).ok().expect("sign in");
    let url = format!("{}/web/api/sign-out", browser.origin);
    let attempt = |origin: Option<&str>, csrf: Option<&str>| {
        let mut request = agent().post(&url).set("cookie", &browser.cookies());
        if let Some(origin) = origin {
            request = request.set("origin", origin);
        }
        if let Some(csrf) = csrf {
            request = request.set("x-postquay-csrf", csrf);
        }
        send(request, Some(json!({}))).status
    };
    let here = browser.origin.as_str();
    assert_eq!(attempt(None, Some(&browser.csrf)), 403);
    assert_eq!(
        attempt(Some("https://evil.example"), Some(&browser.csrf)),
        403
    );
    assert_eq!(attempt(Some("null"), Some(&browser.csrf)), 403);
    assert_eq!(attempt(Some(here), None), 403);
    assert_eq!(attempt(Some(here), Some("wrong")), 403);
    assert_eq!(
        browser.get("/web/api/people").status,
        200,
        "still signed in"
    );
    assert_eq!(attempt(Some(here), Some(&browser.csrf)), 204);
}

#[test]
fn a_browser_session_and_an_api_token_are_not_interchangeable() {
    let server = start();
    let access = token(&server, "sam");
    let browser = Browser::open(&server, &link_code(&server, &access))
        .ok()
        .expect("sign in");
    let bearer = |value: &str, path: &str| {
        send(
            agent()
                .get(&format!("{}{path}", browser.origin))
                .set("authorization", &format!("Bearer {value}")),
            None,
        )
        .status
    };
    assert_eq!(bearer(&access, "/v1/session"), 200);
    assert_eq!(bearer(&browser.session, "/v1/session"), 401);
    assert_eq!(bearer(&access, "/web/api/people"), 401);
}

#[test]
fn removing_a_person_ends_their_browser_at_once() {
    let server = start();
    operator(server.address, &["invite", "maya"]);
    let browser = Browser::open(&server, &link_code(&server, &token(&server, "maya")))
        .ok()
        .expect("sign in");
    assert_eq!(browser.get("/web/api/channels").status, 200);
    operator(server.address, &["remove", "maya"]);
    let refused = browser.get("/web/api/channels");
    assert_eq!(refused.status, 401, "{}", refused.body);
}

#[test]
fn guessing_codes_is_slowed_down() {
    let server = start();
    let guess = || {
        Browser::open(&server, &"2".repeat(24))
            .err()
            .expect("a wrong code")
    };
    let mut blocked = false;
    for _ in 0..40 {
        if guess().status == 429 {
            blocked = true;
            break;
        }
    }
    assert!(
        blocked,
        "wrong codes from one place are refused after a while"
    );
}

/// Everyone can see the keys that act as them and what was done to their
/// account, and nobody's browser outlives the computer or key behind it.
#[test]
fn keys_and_changes_are_visible_to_the_person_they_act_as() {
    let server = start();
    operator(server.address, &["invite", "maya"]);
    let maya = Browser::open(&server, &link_code(&server, &token(&server, "maya")))
        .ok()
        .expect("sign in");
    let key = operator(
        server.address,
        &["key", "create", "--user", "maya", "--label", "nightly"],
    );
    let keys = maya.get("/web/api/keys");
    assert_eq!(keys.status, 200, "{}", keys.body);
    assert_eq!(keys.body["keys"][0]["label"].as_str(), Some("nightly"));
    let activity = maya.get("/web/api/activity");
    let actions: Vec<_> = activity.body["activity"]
        .as_array()
        .expect("activity")
        .iter()
        .map(|entry| entry["action"].as_str().unwrap_or_default())
        .collect();
    assert!(actions.contains(&"key_create"), "{actions:?}");
    assert!(
        !actions.contains(&"bootstrap_admin"),
        "other people's changes stay with administrators: {actions:?}"
    );

    let sam = Browser::open(&server, &link_code(&server, &token(&server, "sam")))
        .ok()
        .expect("sign in");
    operator(
        server.address,
        &["key", "create", "--user", "sam", "--label", "release"],
    );
    assert_eq!(
        sam.get("/web/api/keys").body["keys"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(
        maya.get("/web/api/keys").body["keys"]
            .as_array()
            .map(Vec::len),
        Some(1)
    );

    // A script's key cannot open a browser that would outlive it.
    let (status, issued) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({"key": key["key"]}),
        None,
    );
    assert_eq!(status, 200, "{issued}");
    let (status, refused) = post(
        server.address,
        "/v1/auth/web-link",
        &json!({}),
        issued["access_token"].as_str(),
    );
    assert_eq!(status, 403, "{refused}");
}

#[test]
fn signing_out_a_computer_closes_the_browser_it_opened() {
    let server = start();
    let (status, issued) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({
            "invite": invite(server.address, "sam", None),
            "device": {"hostname_label": "laptop"},
        }),
        None,
    );
    assert_eq!(status, 200, "{issued}");
    let access = issued["access_token"].as_str().expect("token");
    let browser = Browser::open(&server, &link_code(&server, access))
        .ok()
        .expect("sign in");
    let (status, body) = post(
        server.address,
        "/v1/auth/logout",
        &json!({"refresh_secret": issued["refresh_secret"]}),
        None,
    );
    assert!(status < 300, "{body}");
    assert_eq!(browser.get("/web/api/channels").status, 401);
}

/// The person running the server is told whether a link is for someone new,
/// and a removed person's name never quietly becomes theirs again.
#[test]
fn inviting_says_who_the_link_is_for() {
    let server = start();
    let attempt = |args: &[&str]| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_postquay"))
            .arg("server")
            .args(args)
            .args(["--json", "--config"])
            .arg(
                server
                    .directory
                    .as_ref()
                    .expect("directory")
                    .path()
                    .join("server.toml"),
            )
            .output()
            .expect("run postquay");
        serde_json::from_slice::<Value>(&output.stdout).expect("json")
    };
    assert_eq!(attempt(&["invite", "maya"])["data"]["added"], true);
    assert_eq!(attempt(&["invite", "maya"])["data"]["added"], false);
    let refused = attempt(&["invite", "maya", "--admin"]);
    assert_eq!(refused["error"]["code"], "member_exists", "{refused}");

    attempt(&["remove", "maya"]);
    let refused = attempt(&["invite", "maya"]);
    assert_eq!(refused["error"]["code"], "member_removed", "{refused}");
    assert_eq!(attempt(&["invite", "maya", "--new"])["ok"], true);
    let people = attempt(&["people"]);
    let handles: Vec<_> = people["data"]["people"]
        .as_array()
        .expect("people")
        .iter()
        .map(|person| {
            (
                person["handle"].as_str().unwrap_or_default(),
                person["state"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    assert!(handles.contains(&("maya", "removed")), "{handles:?}");
    assert!(handles.contains(&("maya-2", "active")), "{handles:?}");
}

/// Send one request that needs no session, as the server's own page does.
fn open_post(server: &TestServer, path: &str, body: Value) -> Reply {
    let origin = format!("http://{}", server.address);
    send(
        agent()
            .post(&format!("{origin}/web/api{path}"))
            .set("origin", &origin),
        Some(body),
    )
}

fn password_browser(server: &TestServer, reply: &Reply) -> Browser {
    assert_eq!(reply.status, 204, "{}", reply.body);
    let value = |name: &str| {
        reply
            .cookies
            .iter()
            .find_map(|cookie| cookie.strip_prefix(&format!("{name}=")))
            .and_then(|cookie| cookie.split(';').next())
            .expect("cookie")
            .to_owned()
    };
    Browser {
        origin: format!("http://{}", server.address),
        session: value("postquay"),
        csrf: value("postquay-csrf"),
    }
}

/// A browser somebody left open must not hand out a lasting way in.
#[test]
fn a_link_or_key_needs_a_recent_sign_in() {
    let server = start();
    let password = "a synthetic pass phrase";
    let origin = format!("http://{}", server.address);
    let code = invite(server.address, "sam", None);
    let enter = |path: &str, body: Value| {
        send(
            agent()
                .post(&format!("{origin}/web/api{path}"))
                .set("origin", &origin),
            Some(body),
        )
    };
    let joined = enter(
        "/join/password",
        json!({"code": code, "password": password}),
    );
    let browser = password_browser(&server, &joined);
    let person = browser.get("/web/api/state").body["me"]["account_id"].clone();
    let link = format!("/web/api/people/{}/link", person.as_str().expect("account"));
    let asks = [
        ("/web/api/computers", json!({})),
        (
            "/web/api/keys",
            json!({"account_id": person, "label": "ci", "days": 30}),
        ),
        ("/web/api/people", json!({"name": "maya", "admin": false})),
        (link.as_str(), json!({"purpose": "passkey"})),
    ];
    let database = rusqlite::Connection::open(server.database()).expect("database");
    database
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("wait for the server");
    database
        .execute(
            "UPDATE web_sessions SET created_at = '2020-01-01T00:00:00.000Z'",
            [],
        )
        .expect("an old sign-in");
    for (path, body) in &asks {
        let refused = browser.post(path, body.clone());
        assert_eq!(code_of(&refused), Some("passkey_required"), "{path}");
    }
    // Nor more rights. Taking them away needs no question.
    operator(server.address, &["invite", "ravi"]);
    let people = browser.get("/web/api/people").body;
    let ravi = people["people"]
        .as_array()
        .expect("people")
        .iter()
        .find(|person| person["handle"] == "ravi")
        .expect("ravi");
    let ravi = format!(
        "/web/api/people/{}",
        ravi["account_id"].as_str().expect("account")
    );
    let state = |browser: &Browser, body: Value| {
        let reply = browser.change("PATCH", &ravi, body);
        (reply.status, code_of(&reply).map(str::to_owned))
    };
    let asked = (403, Some("passkey_required".to_owned()));
    assert_eq!(state(&browser, json!({"state": "disabled"})), (200, None));
    assert_eq!(state(&browser, json!({"state": "active"})), asked);
    assert_eq!(state(&browser, json!({"role": "admin"})), asked);
    let confirmed = browser.post("/web/api/password/confirm", json!({"password": password}));
    let replaced = browser;
    let browser = password_browser(&server, &confirmed);
    assert_eq!(replaced.get("/web/api/people").status, 401, "it ended");
    for (path, body) in &asks {
        let made = browser.post(path, body.clone());
        assert_eq!(made.status, 200, "{path} {}", made.body);
    }
    for body in [json!({"state": "active"}), json!({"role": "admin"})] {
        assert_eq!(state(&browser, body), (200, None));
    }
}

/// Who may only take part changes nothing that belongs to others, and an
/// administrator gets no key that acts as somebody else.
#[test]
fn a_member_has_no_rights_of_an_administrator() {
    let server = start();
    operator(server.address, &["invite", "ravi"]);
    let join = |name: &str| {
        let code = invite(server.address, name, None);
        let body = json!({"code": code, "password": "a synthetic pass phrase"});
        password_browser(&server, &open_post(&server, "/join/password", body))
    };
    let (sam, maya) = (join("sam"), join("maya"));
    let account = |browser: &Browser| {
        let state = browser.get("/web/api/state").body;
        let id = state["me"]["account_id"].as_str().expect("account");
        id.to_owned()
    };
    let (sam_id, maya_id) = (account(&sam), account(&maya));
    let key = json!({"account_id": sam_id, "label": "release", "days": 30});
    let key = sam.post("/web/api/keys", key).body;
    let key = key["key_id"].as_str().expect("key").to_owned();
    // A computer of the administrator.
    token(&server, "sam");
    let database = support::server::open_db(server.database());
    let device: String = database
        .query_row(
            "SELECT device_id FROM devices WHERE account_id = ?1",
            [&sam_id],
            |row| row.get(0),
        )
        .expect("computer");
    // Whatever these would change, in one text.
    let rows = || -> String {
        database
            .query_row(
                "SELECT (SELECT group_concat(name) FROM organisations) || '/'
                     || (SELECT group_concat(account_id || role || state) FROM org_memberships)
                     || '/' || (SELECT count(*) FROM invites)
                     || '/' || (SELECT group_concat(key_id || COALESCE(revoked_at, '-'))
                                FROM script_keys)
                     || '/' || (SELECT group_concat(device_id || COALESCE(revoked_at, '-'))
                                FROM devices)",
                [],
                |row| row.get(0),
            )
            .expect("rows")
    };
    let before = rows();
    let person = format!("/web/api/people/{sam_id}");
    let link = format!("/web/api/people/{maya_id}/link");
    let computer = format!("/web/api/computers/{device}");
    let removed = format!("/web/api/keys/{key}");
    let own_key = json!({"account_id": maya_id, "label": "mine", "days": 30});
    for (method, path, body) in [
        ("PATCH", "/web/api/organisation", json!({"name": "Mine"})),
        (
            "POST",
            "/web/api/people",
            json!({"name": "eve", "admin": true}),
        ),
        ("POST", link.as_str(), json!({"purpose": "passkey"})),
        ("POST", "/web/api/keys", own_key.clone()),
        ("PATCH", person.as_str(), json!({"role": "member"})),
        ("PATCH", person.as_str(), json!({"state": "disabled"})),
        ("DELETE", person.as_str(), json!({})),
        ("DELETE", computer.as_str(), json!({})),
        ("DELETE", removed.as_str(), json!({})),
    ] {
        let refused = maya.change(method, path, body);
        assert_eq!(refused.status, 403, "{method} {path} {}", refused.body);
        assert_eq!(code_of(&refused), Some("forbidden"), "{method} {path}");
        assert_eq!(rows(), before, "{method} {path}");
    }
    let refused = sam.post("/web/api/keys", own_key);
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert_eq!(code_of(&refused), Some("forbidden"));
    assert_eq!(rows(), before);
}

/// SQLite compares only ASCII letters without regard to capitals.
#[test]
fn a_name_in_any_alphabet_signs_in_in_any_capitals() {
    let server = start();
    let password = "a synthetic pass phrase";
    let made = operator(
        server.address,
        &["invite", "\u{416}\u{435}\u{43d}\u{44f}", "--admin"],
    );
    let link = made["link"].as_str().expect("link").to_owned();
    let code = link.rsplit('/').next().expect("code");
    let joined = open_post(
        &server,
        "/join/password",
        json!({"code": code, "password": password}),
    );
    assert_eq!(joined.status, 204, "{}", joined.body);
    for (name, status) in [
        ("\u{436}\u{435}\u{43d}\u{44f}", 204),
        ("\u{416}\u{415}\u{41d}\u{42f}", 204),
        ("\u{436}\u{435}\u{43d}", 401),
    ] {
        let entered = open_post(
            &server,
            "/sign-in/password",
            json!({"name": name, "password": password}),
        );
        assert_eq!(entered.status, status, "{name} {}", entered.body);
    }

    // The second person of a name, after the first was removed.
    let admin = password_browser(&server, &joined);
    for (returning, password) in [
        (None, "the first synthetic phrase"),
        (Some("new"), "the second synthetic phrase"),
    ] {
        if returning.is_some() {
            operator(server.address, &["remove", "sam-lee"]);
        }
        let made = admin.post(
            "/web/api/people",
            json!({"name": "Sam Lee", "admin": false, "returning": returning}),
        );
        assert_eq!(made.status, 200, "{}", made.body);
        let link = made.body["link"].as_str().expect("link").to_owned();
        let code = link.rsplit('/').next().expect("code");
        let joined = open_post(
            &server,
            "/join/password",
            json!({"code": code, "password": password}),
        );
        assert_eq!(joined.status, 204, "{}", joined.body);
        for name in ["Sam Lee", "sam-lee", "SAM.LEE"] {
            let entered = open_post(
                &server,
                "/sign-in/password",
                json!({"name": name, "password": password}),
            );
            assert_eq!(entered.status, 204, "{name} {}", entered.body);
        }
    }
}

/// A request that waited behind other writes acts for the session as it is then.
#[test]
fn a_sign_in_that_ended_while_a_request_waited_gives_nothing() {
    let server = start();
    let code = invite(server.address, "sam", None);
    let joined = open_post(
        &server,
        "/join/password",
        json!({"code": code, "password": "a synthetic pass phrase"}),
    );
    let browser = password_browser(&server, &joined);
    operator(server.address, &["invite", "ravi"]);
    let people = browser.get("/web/api/people").body;
    let ravi = people["people"]
        .as_array()
        .expect("people")
        .iter()
        .find(|person| person["handle"] == "ravi")
        .expect("ravi")["account_id"]
        .as_str()
        .expect("account")
        .to_owned();
    let person = format!("/web/api/people/{ravi}");
    let link = format!("{person}/link");
    let asks = [
        ("POST", "/web/api/computers", json!({})),
        (
            "POST",
            "/web/api/keys",
            json!({"account_id": ravi, "label": "ci", "days": 30}),
        ),
        (
            "POST",
            "/web/api/people",
            json!({"name": "maya", "admin": false}),
        ),
        ("POST", link.as_str(), json!({"purpose": "passkey"})),
        ("PATCH", person.as_str(), json!({"role": "admin"})),
    ];
    let mut database = rusqlite::Connection::open(server.database()).expect("database");
    database
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("wait for the server");
    for (method, path, body) in &asks {
        // No write of the server can start before this one ends.
        let held = database
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("hold");
        let answer = std::thread::scope(|scope| {
            let asked = scope.spawn(|| browser.change(method, path, body.clone()));
            std::thread::sleep(std::time::Duration::from_millis(700));
            held.execute(
                "UPDATE web_sessions SET created_at = '2020-01-01T00:00:00.000Z'",
                [],
            )
            .expect("an old sign-in");
            held.commit().expect("release");
            asked.join().expect("answer")
        });
        assert_eq!(
            code_of(&answer),
            Some("passkey_required"),
            "{path} {}",
            answer.body
        );
        database
            .execute(
                "UPDATE web_sessions SET created_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
                [],
            )
            .expect("a new sign-in");
    }
}

/// Taking something away needs no recent sign-in, but it does need one.
#[test]
fn a_change_that_waited_behind_the_sign_out_is_not_made() {
    let server = start();
    let code = invite(server.address, "sam", None);
    let joined = open_post(
        &server,
        "/join/password",
        json!({"code": code, "password": "a synthetic pass phrase"}),
    );
    let browser = password_browser(&server, &joined);
    let nobody = "00000000-0000-4000-8000-00000000dead";
    let of = |kind: &str| format!("/web/api/{kind}/{nobody}");
    let (person, computer, key, passkey) =
        (of("people"), of("computers"), of("keys"), of("passkeys"));
    let asks = [
        ("PATCH", "/web/api/organisation", json!({"name": "Other"})),
        ("PATCH", person.as_str(), json!({"state": "disabled"})),
        ("DELETE", person.as_str(), json!({})),
        ("DELETE", computer.as_str(), json!({})),
        ("DELETE", key.as_str(), json!({})),
        ("DELETE", passkey.as_str(), json!({})),
    ];
    let mut database = rusqlite::Connection::open(server.database()).expect("database");
    database
        .busy_timeout(std::time::Duration::from_secs(5))
        .expect("wait for the server");
    for (method, path, body) in &asks {
        let held = database
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .expect("hold");
        let answer = std::thread::scope(|scope| {
            let asked = scope.spawn(|| browser.change(method, path, body.clone()));
            std::thread::sleep(std::time::Duration::from_millis(700));
            held.execute(
                "UPDATE web_sessions SET revoked_at = '2020-01-01T00:00:00.000Z'",
                [],
            )
            .expect("sign out");
            held.commit().expect("release");
            asked.join().expect("answer")
        });
        assert_eq!(answer.status, 401, "{path} {}", answer.body);
        database
            .execute("UPDATE web_sessions SET revoked_at = NULL", [])
            .expect("signed in");
    }
}

/// The whole life of a password: chosen from a link, used to sign in and change
/// things, changed, and replaced by an administrator's link.
#[test]
fn a_person_signs_in_with_a_name_and_password_alone() {
    let server = start();
    let (first, second) = ("correct horse battery", "seven green bicycles");
    let made = operator(server.address, &["invite", "maya", "--admin"]);
    let code = made["link"].as_str().expect("link");
    let code = code.rsplit('/').next().expect("code").to_owned();
    let join = |code: &str, password: &str| {
        open_post(
            &server,
            "/join/password",
            json!({"code": code, "password": password}),
        )
    };
    let weak = join(&code, "maya12345678");
    assert_eq!(code_of(&weak), Some("weak_password"), "{}", weak.body);
    let browser = password_browser(&server, &join(&code, first));
    assert_eq!(code_of(&join(&code, second)), Some("invite_consumed"));

    let state = browser.get("/web/api/state").body;
    assert_eq!(state["me"]["can_change"].as_bool(), Some(true));
    assert_eq!(state["me"]["has_password"].as_bool(), Some(true));
    assert_eq!(state["me"]["has_passkey"].as_bool(), Some(false));
    assert_eq!(state["me"]["handle"].as_str(), Some("maya"));
    let made = browser.post("/web/api/people", json!({"name": "Ravi"}));
    assert_eq!(made.status, 200, "{}", made.body);

    let enter = |name: &str, password: &str| {
        open_post(
            &server,
            "/sign-in/password",
            json!({"name": name, "password": password}),
        )
    };
    let (wrong, unknown) = (enter("maya", second), enter("nobody", first));
    assert_eq!((wrong.status, unknown.status), (401, 401));
    assert_eq!(
        wrong.body, unknown.body,
        "neither says whether the name exists"
    );
    let other = password_browser(&server, &enter("Maya", first));

    let refused = browser.post("/web/api/password", json!({"password": second}));
    assert_eq!(code_of(&refused), Some("wrong_password"));
    let confirm =
        |password: &str| browser.post("/web/api/password/confirm", json!({"password": password}));
    assert_eq!(confirm(second).status, 401);
    let browser = password_browser(&server, &confirm(first));
    let changed = browser.post(
        "/web/api/password",
        json!({"current": first, "password": second}),
    );
    assert_eq!(changed.status, 204, "{}", changed.body);
    assert_eq!(browser.get("/web/api/people").status, 200);
    assert_eq!(other.get("/web/api/people").status, 401);
    assert_eq!(enter("maya", first).status, 401);

    let people = browser.get("/web/api/people").body;
    let maya = people["people"]
        .as_array()
        .expect("people")
        .iter()
        .find(|person| person["handle"] == "maya")
        .expect("maya");
    assert_eq!(maya["can_sign_in"].as_bool(), Some(true));
    let path = format!(
        "/web/api/people/{}/link",
        maya["account_id"].as_str().expect("id")
    );
    let link = browser.post(&path, json!({"purpose": "passkey"})).body;
    let code = link["link"].as_str().expect("link").rsplit('/').next();
    password_browser(&server, &join(code.expect("code"), "third time is fine"));
    assert_eq!(browser.get("/web/api/people").status, 401);
    assert_eq!(enter("maya", second).status, 401);

    // Neither the terminal log nor the database holds a password.
    let (_, log, directory) = server.stop_keep_directory();
    assert!(!log.is_empty(), "there is a log to look at");
    for password in [first, second, "third time is fine"] {
        assert!(!log.contains(password), "the log holds a password");
    }
    for entry in std::fs::read_dir(directory.path())
        .expect("files")
        .flatten()
    {
        let bytes = std::fs::read(entry.path()).unwrap_or_default();
        for password in [first, second, "third time is fine"] {
            assert!(
                !bytes
                    .windows(password.len())
                    .any(|part| part == password.as_bytes()),
                "{:?} holds a password",
                entry.path()
            );
        }
    }
}

#[test]
fn guessing_a_password_is_slowed_down() {
    let server = start();
    let code = invite(server.address, "maya", None);
    let right = "correct horse battery";
    let reply = open_post(
        &server,
        "/join/password",
        json!({"code": code, "password": right}),
    );
    assert_eq!(reply.status, 204, "{}", reply.body);
    let enter = |password: &str| {
        let body = json!({"name": "maya", "password": password});
        open_post(&server, "/sign-in/password", body).status
    };
    let guesses: Vec<u16> = (0..11).map(|_| enter("a wrong guess")).collect();
    assert_eq!(guesses[..10], [401; 10]);
    assert_eq!(guesses[10], 429);
    assert_eq!(enter(right), 429, "the right one waits as well");
}

/// Guesses from many places block one person, and a reset link lets them back
/// in at once.
#[test]
fn a_reset_link_ends_the_wait_after_too_many_guesses() {
    let server = start();
    let choose = |code: &str, password: &str| {
        let body = json!({"code": code, "password": password});
        open_post(&server, "/join/password", body).status
    };
    let code = invite(server.address, "maya", None);
    assert_eq!(choose(&code, "correct horse battery"), 204);
    // A proxy on this machine names the real source, so each guess has its own.
    let enter = |source: u8, password: &str| {
        let origin = format!("http://{}", server.address);
        let request = agent()
            .post(&format!("{origin}/web/api/sign-in/password"))
            .set("x-forwarded-for", &format!("192.0.2.{source}"))
            .set("origin", &origin);
        send(request, Some(json!({"name": "maya", "password": password}))).status
    };
    for source in 1..=10 {
        assert_eq!(enter(source, "a wrong guess"), 401);
    }
    assert_eq!(enter(11, "correct horse battery"), 429);
    let made = operator(server.address, &["reset", "maya"]);
    let code = made["link"].as_str().expect("link").rsplit('/').next();
    assert_eq!(choose(code.expect("code"), "seven green bicycles"), 204);
    assert_eq!(enter(12, "seven green bicycles"), 204);
}

#[test]
fn one_conversation_can_be_read_on_its_own() {
    let server = start();
    let token = token(&server, "sam");
    let call = |path: &str, body: Value| {
        let (status, body) = post(server.address, path, &body, Some(&token));
        assert_eq!(status, 201, "{path}: {body}");
        body
    };
    let channel = call("/v1/channels", json!({"name": "pilot", "agent": "infra"}));
    let id = channel["channel_id"].as_str().expect("channel");
    let session = call(
        "/v1/sessions",
        json!({"channel_id": id, "agent_id": channel["agent_id"], "tool_label": "postquay"}),
    );
    let ids: Vec<String> = (0..2).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    for message_id in &ids {
        call(
            &format!("/v1/channels/{id}/messages"),
            json!({
                "message_id": message_id,
                "operation_id": uuid::Uuid::new_v4().to_string(),
                "generation": 1,
                "session_id": session["session_id"],
                "kind": "status",
                "subject": "synthetic",
                "body": "synthetic",
            }),
        );
    }
    let Ok(browser) = Browser::open(&server, &link_code(&server, &token)) else {
        panic!("the link opens a browser");
    };
    let path = format!("/web/api/channels/{id}/messages");
    let all = browser.get(&path).body;
    assert_eq!(all["messages"].as_array().map(Vec::len), Some(2), "{all}");
    assert!(all["retention_revision"].is_i64(), "{all}");
    let one = browser.get(&format!("{path}?thread_id={}", ids[1])).body;
    let messages = one["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 1, "{one}");
    assert_eq!(messages[0]["message_id"], ids[1].as_str());
}

#[test]
fn the_web_app_knows_an_address_that_was_set_later() {
    let server = start_with(&[]);
    let state = |server: &TestServer| {
        let origin = format!("http://{}", server.address);
        send(agent().get(&format!("{origin}/web/api/state")), None).body
    };
    assert_eq!(state(&server)["address_is_set"], false);
    operator(
        server.address,
        &[
            "setup",
            "--organisation",
            "Synthetic",
            "--name",
            "sam",
            "--address",
            "https://chat.example.test",
        ],
    );
    let set = state(&server);
    assert_eq!(set["address_is_set"], true, "{set}");
    assert_eq!(set["address"], "https://chat.example.test");
}

/// The configuration wins, so another address is refused instead of dropped.
#[test]
fn setup_refuses_an_address_that_the_configuration_overrides() {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let text = config_text(directory.path(), "127.0.0.1:0", &[]);
    let text: String = text
        .lines()
        .filter(|line| !line.starts_with("public_origin"))
        .map(|line| format!("{line}\n"))
        .collect();
    let text = format!("public_origin = \"https://a.example.test\"\n{text}");
    std::fs::write(&config, text).expect("write config");
    let setup = |address: &str| {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_postquay"))
            .args(["server", "setup", "--config"])
            .arg(&config)
            .args([
                "--organisation",
                "Synthetic",
                "--name",
                "sam",
                "--address",
                address,
            ])
            .arg("--json")
            .output()
            .expect("run setup");
        String::from_utf8(output.stdout).expect("text")
    };
    let refused = setup("https://b.example.test");
    assert!(
        refused.contains("invalid_request") && refused.contains("public_origin"),
        "{refused}"
    );
    let done = setup("https://a.example.test/");
    assert!(done.contains("https://a.example.test/join/"), "{done}");
}

/// An open page hears about the channels its person can see, and no others.
#[test]
fn an_open_page_only_hears_about_visible_channels() {
    use std::io::BufRead;
    let server = start();
    let (sam, kim) = (token(&server, "sam"), token(&server, "kim"));
    let page = Browser::open(&server, &link_code(&server, &kim)).unwrap_or_else(|reply| {
        panic!("{}: {}", reply.status, reply.body);
    });
    let events = agent()
        .get(&format!("{}/web/api/live", page.origin))
        .set("cookie", &page.cookies())
        .call()
        .expect("live updates");
    let mut lines = std::io::BufReader::new(events.into_reader()).lines();
    let create = |name: &str, token: &str| {
        let body = json!({
            "name": name, "agent": "builder",
        });
        let (status, channel) = post(server.address, "/v1/channels", &body, Some(token));
        assert_eq!(status, 201, "{channel}");
        channel["channel_id"].as_str().expect("channel").to_owned()
    };
    let secret = create("secret", &sam);
    let mine = create("mine", &kim);
    let heard = lines
        .find_map(|line| {
            line.expect("event")
                .strip_prefix("data: ")
                .map(str::to_owned)
        })
        .expect("data");
    assert!(heard.contains(&mine) && !heard.contains(&secret), "{heard}");
    // An open page does not hold up a server that stops.
    let started = std::time::Instant::now();
    let (status, stderr) = server.stop_gracefully();
    assert!(status.is_some_and(|status| status.success()), "{stderr}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

/// Answers for one person are not kept by a browser or a proxy, whatever stands
/// in front of the server.
#[test]
fn no_cache_keeps_what_the_web_app_was_told() {
    let server = start();
    let page = Browser::open(&server, &link_code(&server, &token(&server, "sam")))
        .unwrap_or_else(|reply| panic!("{}: {}", reply.status, reply.body));
    for path in ["state", "people", "live"] {
        let answer = agent()
            .get(&format!("{}/web/api/{path}", page.origin))
            .set("cookie", &page.cookies())
            .call()
            .expect(path);
        assert_eq!(answer.header("cache-control"), Some("no-store"), "{path}");
        assert_eq!(answer.header("x-content-type-options"), Some("nosniff"));
    }
}

/// Anybody can send a made-up secret. It is refused without the one thread that
/// changes the database, so it cannot keep others waiting.
#[test]
fn a_made_up_secret_never_reaches_the_writer() {
    let server = start();
    let busy = support::server::open_db(server.database());
    busy.execute_batch("BEGIN IMMEDIATE").expect("lock");
    for path in ["refresh", "logout"] {
        let (status, body) = post(
            server.address,
            &format!("/v1/auth/{path}"),
            &json!({"refresh_secret": "pqr_made-up"}),
            None,
        );
        assert_eq!(status, 401, "{body}");
    }
}

/// Neither can somebody with a secret that stopped working long ago: a
/// signed-out computer, a removed person or a revoked computer.
#[test]
fn a_secret_that_is_over_never_reaches_the_writer() {
    let server = start();
    let sign_in = |name: &str| -> String {
        let (status, issued) = post(
            server.address,
            "/v1/auth/exchange",
            &json!({
                "invite": invite(server.address, name, None),
                "device": {"hostname_label": "laptop"},
            }),
            None,
        );
        assert_eq!(status, 200, "{issued}");
        issued["refresh_secret"]
            .as_str()
            .expect("secret")
            .to_owned()
    };
    let call = |path: &str, secret: &str| {
        post(
            server.address,
            &format!("/v1/auth/{path}"),
            &json!({"refresh_secret": secret}),
            None,
        )
    };
    let signed_out = sign_in("sam");
    assert_eq!(call("logout", &signed_out).0, 200);
    let reused = sign_in("robin");
    let (status, renewed) = call("refresh", &reused);
    assert_eq!(status, 200, "{renewed}");
    // The answer arrived, so the next use of the old secret is no repetition.
    let token = renewed["access_token"].as_str().expect("token");
    assert_eq!(get(server.address, "/v1/session", Some(token)).0, 200);
    let (_, first) = call("refresh", &reused);
    assert_eq!(first["error"]["code"], "refresh_reuse", "{first}");
    // An invite that connected a computer, one that was withdrawn, and a key.
    let used = invite(server.address, "sam", None);
    let exchange = |secret: Value| {
        let (status, body) = post(server.address, "/v1/auth/exchange", &secret, None);
        (status, body["error"]["code"].clone())
    };
    let connect = json!({"invite": used, "device": {"hostname_label": "laptop"}});
    assert_eq!(exchange(connect.clone()).0, 200);
    let made = operator(
        server.address,
        &["key", "create", "--user", "sam", "--label", "nightly"],
    );
    let key = json!({"key": made["key"]});
    assert_eq!(exchange(key.clone()).0, 200, "{made}");
    let busy = support::server::open_db(server.database());
    // Their name is not allowed to turn the operator's terminal around.
    let named = operator(server.address, &["invite", "Rob\u{202e}in"]);
    assert_eq!(named["name"], "Rob\u{202e}in");
    let withdrawn = invite(server.address, "robin", None);
    busy.execute_batch(
        "UPDATE script_keys SET revoked_at = expires_at;
         UPDATE invites SET revoked_at = expires_at WHERE connected_at IS NULL;",
    )
    .expect("revoke");
    busy.execute_batch("BEGIN IMMEDIATE").expect("lock");
    assert_eq!(exchange(connect), (410, json!("invite_consumed")));
    assert_eq!(exchange(key), (401, json!("device_revoked")));
    for path in ["join/start", "join"] {
        let body = match path {
            "join/start" => json!({"code": withdrawn}),
            _ => json!({"code": withdrawn, "label": "laptop", "passkey": {}}),
        };
        let origin = format!("http://{}", server.address);
        let request = agent()
            .post(&format!("{origin}/web/api/{path}"))
            .set("origin", &origin);
        let answer = send(request, Some(body)).body;
        assert_eq!(
            answer["error"]["code"], "invite_consumed",
            "{path}: {answer}"
        );
    }
    for secret in [&signed_out, &reused] {
        let (status, body) = call("logout", secret);
        assert_eq!((status, &body["revoked"]), (200, &json!(true)), "{body}");
        let (status, body) = call("refresh", secret);
        assert_eq!(status, 401, "{body}");
        assert_eq!(body["error"]["code"], "grant_revoked", "{body}");
    }
}

/// TESTA38-003: HTTP integration coverage for `/web/api/approvals*`,
/// `/web/api/channels/.../attachments/...`, and `/web/api/setup`.
#[cfg(unix)]
#[test]
fn web_approvals_attachments_and_setup_security_surfaces() {
    let org_b = "00000000-0000-4000-8000-0000000000b2";
    let server = start_with(&[
        OrganisationSeed {
            id: ORG,
            name: "Synthetic",
            admin: "sam",
        },
        OrganisationSeed {
            id: org_b,
            name: "Other",
            admin: "alex",
        },
    ]);

    // 1. Sign in Sam (admin, org A) with password AND via view-only `postquay web` link,
    //    plus Ravi (member, org A) and Alex (admin, org B).
    let sam_pw = "a synthetic admin phrase";
    let sam_code = invite(server.address, "sam", Some(ORG));
    let sam_joined = open_post(
        &server,
        "/join/password",
        json!({"code": sam_code, "password": sam_pw}),
    );
    assert_eq!(sam_joined.status, 204, "{}", sam_joined.body);
    let sam_browser = password_browser(&server, &sam_joined);
    let (status, sam_ex) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({
            "invite": invite(server.address, "sam", Some(ORG)),
            "device": {"hostname_label": "laptop"},
        }),
        None,
    );
    assert_eq!(status, 200, "{sam_ex}");
    let sam_token = sam_ex["access_token"].as_str().expect("token").to_owned();
    let sam_view_only = Browser::open(&server, &link_code(&server, &sam_token))
        .ok()
        .expect("view-only");

    operator(
        server.address,
        &["invite", "ravi", "--organisation", "Synthetic"],
    );
    let ravi_code = invite(server.address, "ravi", Some(ORG));
    let ravi_joined = open_post(
        &server,
        "/join/password",
        json!({"code": ravi_code, "password": "a synthetic member phrase"}),
    );
    assert_eq!(ravi_joined.status, 204, "{}", ravi_joined.body);
    let ravi_browser = password_browser(&server, &ravi_joined);

    let alex_code = invite(server.address, "alex", Some(org_b));
    let alex_joined = open_post(
        &server,
        "/join/password",
        json!({"code": alex_code, "password": "a synthetic other org phrase"}),
    );
    assert_eq!(alex_joined.status, 204, "{}", alex_joined.body);
    let alex_browser = password_browser(&server, &alex_joined);

    // Create a channel, upload + commit an attachment, then test browser attachment download.
    let (status, ch) = post(
        server.address,
        "/v1/channels",
        &json!({"name": "web-sec", "agent": "lead"}),
        Some(&sam_token),
    );
    assert_eq!(status, 201, "{ch}");
    let channel_id = ch["channel_id"].as_str().expect("channel_id").to_owned();
    let channel_path = format!("/web/api/channels/{channel_id}");
    let history = format!("{channel_path}/retention/preview");
    let empty = sam_browser.post(
        &history,
        json!({"scope":"server","older_than_seconds":86400}),
    );
    assert_eq!(empty.status, 200, "{}", empty.body);
    assert_eq!(empty.body["empty"], true);
    assert_eq!(
        ravi_browser
            .post(
                &history,
                json!({"scope":"server","older_than_seconds":86400})
            )
            .status,
        404,
    );
    let lifecycle = format!("{channel_path}/lifecycle");
    let preview_path = format!("{lifecycle}/preview");
    let open = sam_view_only.get(&lifecycle);
    assert_eq!(open.status, 200, "{}", open.body);
    assert_eq!(open.body["phase"], "open");
    let read_only = sam_view_only.post(&preview_path, json!({"action":"archive"}));
    assert_eq!(code_of(&read_only), Some("passkey_required"));
    assert_eq!(alex_browser.get(&lifecycle).status, 404);
    let preview = sam_browser.post(&preview_path, json!({"action":"archive"}));
    assert_eq!(preview.status, 200, "{}", preview.body);
    assert_eq!(preview.body["phase"], "open");
    let invalid_confirmation = sam_browser.post(
        &format!("{lifecycle}/archive"),
        json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "ticket_id": preview.body["ticket_id"],
            "confirm": "CANCEL",
        }),
    );
    assert_eq!(
        code_of(&invalid_confirmation),
        Some("confirmation_required")
    );
    assert_eq!(sam_browser.get(&lifecycle).body["phase"], "open");
    let agent_id = ch["agent_id"].as_str().expect("agent_id").to_owned();
    let (status, sess) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id": channel_id, "agent_id": agent_id, "tool_label": "postquay"}),
        Some(&sam_token),
    );
    assert_eq!(status, 201, "{sess}");
    let session_id = sess["session_id"].as_str().expect("session_id").to_owned();

    let bytes = b"synthetic web attachment bytes";
    let sha = {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(bytes))
    };
    let msg_id = uuid::Uuid::new_v4().to_string();
    let op_id = uuid::Uuid::new_v4().to_string();
    let (status, res) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/uploads"),
        &json!({
            "session_id": session_id,
            "operation_id": op_id,
            "message_id": msg_id,
            "generation": 1,
            "manifest_index": 1,
            "name": "report.txt",
            "size_bytes": bytes.len(),
            "sha256": sha,
        }),
        Some(&sam_token),
    );
    assert!(matches!(status, 200 | 201), "{res}");
    let upload_id = res["upload_id"].as_str().expect("upload_id");
    let patch_resp = agent()
        .request(
            "PATCH",
            &format!("http://{}/v1/uploads/{upload_id}?offset=0", server.address),
        )
        .set("authorization", &format!("Bearer {sam_token}"))
        .set("content-type", "application/octet-stream")
        .send_bytes(bytes)
        .expect("patch");
    assert_eq!(patch_resp.status(), 200);
    let (status, comp) = post(
        server.address,
        &format!("/v1/uploads/{upload_id}/complete"),
        &json!({}),
        Some(&sam_token),
    );
    assert_eq!(status, 200, "{comp}");
    let (status, pub_msg) = post(
        server.address,
        &format!("/v1/channels/{channel_id}/messages"),
        &json!({
            "message_id": msg_id,
            "operation_id": op_id,
            "generation": 1,
            "session_id": session_id,
            "kind": "status",
            "body": "attached",
            "attachments": [{
                "upload_id": upload_id,
                "manifest_index": 1,
                "name": "report.txt",
                "size_bytes": bytes.len(),
                "sha256": sha,
            }],
        }),
        Some(&sam_token),
    );
    assert_eq!(status, 201, "{pub_msg}");

    // 2. Browser attachment download route: headers, bytes, cross-org 404, sign-out 401.
    let dl_path = format!("/web/api/channels/{channel_id}/messages/{msg_id}/attachments/1");
    let dl_resp = agent()
        .get(&format!("{}{dl_path}", sam_browser.origin))
        .set("cookie", &sam_browser.cookies())
        .call()
        .expect("download");
    assert_eq!(dl_resp.status(), 200);
    assert!(
        dl_resp
            .header("content-disposition")
            .unwrap_or_default()
            .starts_with("attachment;"),
        "expected attachment Content-Disposition"
    );
    assert_eq!(dl_resp.header("x-content-type-options"), Some("nosniff"));
    assert_eq!(dl_resp.header("cache-control"), Some("no-store"));
    let mut downloaded = Vec::new();
    std::io::Read::read_to_end(&mut dl_resp.into_reader(), &mut downloaded).expect("read");
    assert_eq!(downloaded, bytes);

    // Cross-org download must return uniform 404.
    assert_eq!(alex_browser.get(&dl_path).status, 404);

    // Browser sign-out invalidates attachment download (401).
    let sign_out_browser = Browser::open(&server, &link_code(&server, &sam_token))
        .ok()
        .expect("b2");
    assert_eq!(
        sign_out_browser.post("/web/api/sign-out", json!({})).status,
        204
    );
    assert_eq!(sign_out_browser.get(&dl_path).status, 401);

    // 3. Approvals HTTP surface: trigger pending archive approval, list/read/approve,
    //    reject view-only session (403 passkey_required), uniform 404 for other member/org.
    let archive_path = format!("{lifecycle}/archive");
    let archive = json!({
        "ticket_id": preview.body["ticket_id"],
        "confirm": preview.body["phrase"],
        "operation_id": uuid::Uuid::new_v4().to_string(),
    });
    let pending_archive = sam_browser.post(&archive_path, archive.clone());
    assert_eq!(pending_archive.status, 403, "{}", pending_archive.body);
    assert_eq!(code_of(&pending_archive), Some("approval_required"));
    let approval_id = pending_archive.body["approval_id"]
        .as_str()
        .expect("approval_id")
        .to_owned();

    let listed = sam_browser.get("/web/api/approvals");
    assert_eq!(listed.status, 200, "{}", listed.body);
    assert!(
        listed.body["approvals"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["approval_id"] == approval_id),
        "{}",
        listed.body
    );
    let single = sam_browser.get(&format!("/web/api/approvals/{approval_id}"));
    assert_eq!(single.status, 200, "{}", single.body);
    assert_eq!(single.body["approved"], false);

    // Other member (same org) and admin in another org get uniform 404.
    assert_eq!(
        ravi_browser
            .get(&format!("/web/api/approvals/{approval_id}"))
            .status,
        404
    );
    assert_eq!(
        alex_browser
            .get(&format!("/web/api/approvals/{approval_id}"))
            .status,
        404
    );

    // View-only `postquay web` session cannot approve or start approval (403 passkey_required).
    let vo_approve = sam_view_only.post(
        &format!("/web/api/approvals/{approval_id}"),
        json!({"password": sam_pw}),
    );
    assert_eq!(vo_approve.status, 403, "{}", vo_approve.body);
    assert_eq!(code_of(&vo_approve), Some("passkey_required"));
    let vo_start = sam_view_only.post(
        &format!("/web/api/approvals/{approval_id}/start"),
        json!({}),
    );
    assert_eq!(vo_start.status, 403, "{}", vo_start.body);
    assert_eq!(code_of(&vo_start), Some("passkey_required"));

    // Password-authenticated requester approves it and completes the archive.
    let approved = sam_browser.post(
        &format!("/web/api/approvals/{approval_id}"),
        json!({"password": sam_pw}),
    );
    assert_eq!(approved.status, 200, "{}", approved.body);
    assert_eq!(approved.body["approved"], true);
    let archived = sam_browser.post(&archive_path, archive);
    assert_eq!(archived.status, 200, "{}", archived.body);
    assert_eq!(sam_browser.get(&lifecycle).body["phase"], "archived");

    // 4. First-run `/web/api/setup` on an unconfigured server with a terminal stderr.
    let setup_dir = private_tempdir();
    let setup_config = setup_dir.path().join("server.toml");
    let setup_text: String = config_text(setup_dir.path(), "127.0.0.1:0", &[])
        .lines()
        .filter(|line| !line.starts_with("public_origin"))
        .map(|line| format!("{line}\n"))
        .collect();
    std::fs::write(&setup_config, setup_text).expect("write setup config");
    let (mut master, mut slave) = (0, 0);
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    let mut master: std::fs::File = unsafe { std::os::fd::FromRawFd::from_raw_fd(master) };
    let slave: std::fs::File = unsafe { std::os::fd::FromRawFd::from_raw_fd(slave) };
    let setup_child = std::process::Command::new(env!("CARGO_BIN_EXE_postquay"))
        .args(["serve", "--config", setup_config.to_str().unwrap()])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(slave)
        .spawn()
        .expect("spawn unconfigured server");
    struct StopChild(Option<std::process::Child>);
    impl Drop for StopChild {
        fn drop(&mut self) {
            if let Some(mut c) = self.0.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
    let _setup_guard = StopChild(Some(setup_child));
    // Read setup link from PTY master.
    let flags = unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&master), libc::F_GETFL) };
    unsafe {
        libc::fcntl(
            std::os::fd::AsRawFd::as_raw_fd(&master),
            libc::F_SETFL,
            flags | libc::O_NONBLOCK,
        );
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    let mut pty_out = String::new();
    let (setup_origin, setup_code) = loop {
        let mut buf = [0u8; 1024];
        match std::io::Read::read(&mut master, &mut buf) {
            Ok(n) if n > 0 => pty_out.push_str(&String::from_utf8_lossy(&buf[..n])),
            _ => {}
        }
        if let Some(idx) = pty_out.find("http://") {
            let tail = &pty_out[idx..];
            if let Some(end) = tail.find(['\r', '\n', ' ']) {
                let url = &tail[..end];
                if let Some((origin, code)) = url.split_once("/setup#")
                    && !code.is_empty()
                {
                    break (origin.to_owned(), code.to_owned());
                }
            }
        }
        assert!(
            std::time::Instant::now() < deadline,
            "never saw setup link on PTY: {pty_out:?}"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let setup_post = |body: Value| {
        send(
            agent()
                .post(&format!("{setup_origin}/web/api/setup"))
                .set("origin", &setup_origin),
            Some(body),
        )
    };
    // Wrong setup code -> 404 invite_not_found.
    let bad_setup = setup_post(json!({
        "code": "wrongcode123",
        "organisation": "Fresh Org",
        "name": "Pat",
        "address": setup_origin,
    }));
    assert_eq!(bad_setup.status, 404, "{}", bad_setup.body);
    assert_eq!(code_of(&bad_setup), Some("invite_not_found"));

    // Valid setup code -> 200 with join link.
    let ok_setup = setup_post(json!({
        "code": setup_code,
        "organisation": "Fresh Org",
        "name": "Pat",
        "address": setup_origin,
    }));
    assert_eq!(ok_setup.status, 200, "{}", ok_setup.body);
    assert!(
        ok_setup.body["link"]
            .as_str()
            .unwrap_or_default()
            .starts_with(&format!("{setup_origin}/join/")),
        "{}",
        ok_setup.body
    );

    // Replay of the setup code after setup completes -> 409 already_set_up.
    let replay = setup_post(json!({
        "code": setup_code,
        "organisation": "Fresh Org",
        "name": "Pat",
        "address": setup_origin,
    }));
    assert_eq!(replay.status, 409, "{}", replay.body);
    assert_eq!(code_of(&replay), Some("already_set_up"));
}

#[test]
fn review_queue_is_visible_to_the_participants_and_respects_a_withdrawn_browser() {
    let server = start_with(&[]);
    let address = format!("http://{}", server.address);
    operator(
        server.address,
        &[
            "setup",
            "--organisation",
            "Synthetic",
            "--name",
            "sam",
            "--address",
            &address,
        ],
    );
    operator(server.address, &["invite", "maya"]);
    operator(server.address, &["invite", "lee"]);
    let author = token(&server, "sam");
    let reviewer = token(&server, "maya");
    let observer = token(&server, "lee");
    let (created, channel) = post(
        server.address,
        "/v1/channels",
        &json!({"name":"revision-review","agent":"author","visibility":"team_open","history_policy":"from_join"}),
        Some(&author),
    );
    assert_eq!(created, 201, "{channel}");
    let id = channel["channel_id"].as_str().unwrap();
    let join = |access: &str, name: &str| {
        let (status, result) = post(
            server.address,
            &format!("/v1/channels/{id}/join"),
            &json!({"agent_name":name}),
            Some(access),
        );
        assert_eq!(status, 201, "{result}");
    };
    join(&reviewer, "reviewer");
    let (created, session) = post(
        server.address,
        "/v1/sessions",
        &json!({"channel_id":id,"agent_id":channel["agent_id"],"tool_label":"synthetic"}),
        Some(&author),
    );
    assert_eq!(created, 201, "{session}");
    let head = "b".repeat(40);
    let (status, review) = post(
        server.address,
        &format!("/v1/channels/{id}/reviews"),
        &json!({
            "session_id":session["session_id"],"generation":1,
            "review":{"operation_id":uuid::Uuid::new_v4().to_string(),"reviewer":"reviewer",
                      "target":{"repository":"synthetic","base":"a".repeat(40),"head":head,"scope":"Private review scope"}}
        }),
        Some(&author),
    );
    assert_eq!(status, 200, "{review}");
    let task_id = uuid::Uuid::new_v4().to_string();
    let (shared, task) = post(
        server.address,
        &format!("/v1/channels/{id}/task-memory"),
        &json!({
            "session_id": session["session_id"],
            "generation": 1,
            "task_id": task_id,
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "records": [{
                "source_event_id": uuid::Uuid::new_v4().to_string(),
                "kind": "brief",
                "title": "Shared task fixture",
                "text": "Verify the shared task visibility boundary",
            }],
        }),
        Some(&author),
    );
    assert_eq!(shared, 200, "{task}");
    join(&observer, "observer");
    let path = format!("/web/api/channels/{id}");
    let reviewer = Browser::open(&server, &link_code(&server, &reviewer))
        .ok()
        .unwrap();
    let observer = Browser::open(&server, &link_code(&server, &observer))
        .ok()
        .unwrap();
    let page = reviewer.get(&path);
    assert_eq!(page.status, 200, "{}", page.body);
    assert_eq!(page.body["reviews"][0]["review_id"], review["review_id"]);
    assert_eq!(page.body["reviews"][0]["head"], head);
    assert_eq!(page.body["reviews"][0]["status"], "review_requested");
    assert!(!page.body.to_string().contains("Private review scope"));
    let hidden = observer.get(&path);
    assert_eq!(hidden.status, 200, "{}", hidden.body);
    assert_eq!(hidden.body["reviews"], json!([]));
    let task_path = format!("{path}/tasks?task_id={task_id}");
    let shared = reviewer.get(&task_path);
    assert_eq!(shared.status, 200, "{}", shared.body);
    assert_eq!(
        shared.body["events"][0]["record"]["title"],
        "Shared task fixture"
    );
    assert_eq!(observer.get(&task_path).status, 404);
    let detail_path = format!(
        "{path}/reviews/{}?pass=1",
        review["review_id"].as_str().unwrap()
    );
    let detail = reviewer.get(&detail_path);
    assert_eq!(detail.status, 200, "{}", detail.body);
    assert_eq!(detail.body["target"]["revision"]["head"], head);
    assert_eq!(
        detail.body["target"]["revision"]["scope"],
        "Private review scope"
    );
    assert_eq!(observer.get(&detail_path).status, 404);
    let mut expected =
        std::collections::BTreeSet::from([review["review_id"].as_str().unwrap().to_owned()]);
    for _ in 0..17 {
        let (status, review) = post(
            server.address,
            &format!("/v1/channels/{id}/reviews"),
            &json!({
                "session_id":session["session_id"],"generation":1,
                "review":{"operation_id":uuid::Uuid::new_v4().to_string(),"reviewer":"reviewer",
                          "target":{"repository":"synthetic","base":"a".repeat(40),"head":head,"scope":"Private review scope"}}
            }),
            Some(&author),
        );
        assert_eq!(status, 200, "{review}");
        expected.insert(review["review_id"].as_str().unwrap().to_owned());
    }
    let first = reviewer.get(&path);
    let reviews = first.body["reviews"].as_array().unwrap();
    assert_eq!(reviews.len(), 16);
    let after = first.body["reviews_next_after"]
        .as_str()
        .expect("next page");
    let next_path = format!("{path}/reviews?after={after}");
    let next = reviewer.get(&next_path);
    assert_eq!(next.status, 200);
    assert!(next.body["next_after"].is_null());
    let remaining = next.body["reviews"].as_array().unwrap();
    assert_eq!(remaining.len(), 2);
    let shown = reviews
        .iter()
        .chain(remaining)
        .map(|row| row["review_id"].as_str().unwrap().to_owned())
        .collect::<std::collections::BTreeSet<_>>();
    assert_eq!(shown, expected);
    assert_eq!(observer.get(&next_path).body["reviews"], json!([]));

    // The author account owns both participants of this review. Its browser
    // sees one review even though both indexed participant pages select it.
    let account: String = support::server::open_db(server.database())
        .query_row(
            "SELECT account_id FROM channel_agents WHERE agent_id = ?1",
            [channel["agent_id"].as_str().unwrap()],
            |row| row.get(0),
        )
        .expect("author account");
    let (status, invitation) = post(
        server.address,
        &format!("/v1/channels/{id}/invitations"),
        &json!({"intended_account_id":account,"agent_name":"author-second"}),
        Some(&author),
    );
    assert_eq!(status, 201, "{invitation}");
    let (_, link) = invitation["invite"]
        .as_str()
        .unwrap()
        .split_once("/join/")
        .unwrap();
    let (invite_id, secret) = link.split_once('#').unwrap();
    let (status, redeemed) = post(
        server.address,
        "/v1/invitations/redeem",
        &json!({"invite_id":invite_id,"secret":secret}),
        Some(&author),
    );
    assert_eq!(status, 200, "{redeemed}");
    let (status, same_account) = post(
        server.address,
        &format!("/v1/channels/{id}/reviews"),
        &json!({
            "session_id":session["session_id"],"generation":1,
            "review":{"operation_id":uuid::Uuid::new_v4().to_string(),"reviewer":"author-second",
                      "target":{"repository":"synthetic","base":"a".repeat(40),"head":head,"scope":"Two agents of one account"}}
        }),
        Some(&author),
    );
    assert_eq!(status, 200, "{same_account}");
    let author_browser = Browser::open(&server, &link_code(&server, &author))
        .ok()
        .unwrap();
    let first = author_browser.get(&path);
    let after = first.body["reviews_next_after"]
        .as_str()
        .expect("author cursor");
    let next = author_browser.get(&format!("{path}/reviews?after={after}"));
    let all = first.body["reviews"]
        .as_array()
        .unwrap()
        .iter()
        .chain(next.body["reviews"].as_array().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(all.len(), 19);
    assert_eq!(
        all.iter()
            .filter(|row| row["review_id"] == same_account["review_id"])
            .count(),
        1
    );
    assert!(next.body["next_after"].is_null());

    operator(server.address, &["remove", "maya"]);
    assert_eq!(reviewer.get(&path).status, 401);
    assert_eq!(reviewer.get(&next_path).status, 401);
}

#[test]
fn a_generic_action_decision_requires_human_reauthentication_and_binds_the_scope() {
    let server = start();
    let password = "violet synthetic river phrase";
    let joined = open_post(
        &server,
        "/join/password",
        json!({"code":invite(server.address,"sam",None),"password":password}),
    );
    let browser = password_browser(&server, &joined);
    let admin_token = token(&server, "sam");
    let fleet = |payload: Value| {
        post(
            server.address,
            "/v1/projects/fleet",
            &payload,
            Some(&admin_token),
        )
    };
    let (status, created) = fleet(json!({"action":"create","project":"approvals","agent":"lead"}));
    assert_eq!(status, 200, "{created}");
    let (status, registered) = fleet(json!({
        "action":"register","project":"approvals","role":"lead","harness":"codex",
        "repo":"fixture","worktree_path":"/fixture","branch":"main","resume_command":"postquay run codex",
    }));
    assert_eq!(status, 200, "{registered}");
    let channel = &registered["default_channel"]["channel_id"];
    let submit = |scope: &str| {
        let (status, body) = fleet(
            json!({"action":"mobility","project":"approvals","operation":{
                "kind":"approval_request","channel_id":channel,
                "fence":{"role":"lead","lease_epoch":1,"restore_epoch":registered["restore_epoch"]},
                "input":{"operation_id":uuid::Uuid::new_v4().to_string(),"action_class":"release",
                         "target":"fixture repository","scope":scope,"digest":"bc".repeat(32)},
            }}),
        );
        assert_eq!(status, 200, "{body}");
        body["request"]["request_id"].as_str().unwrap().to_owned()
    };
    let first = submit("staging");
    let second = submit("production");
    let open = |id: &str| format!("/web/api/action-approvals/{id}");
    let view_only = Browser::open(&server, &link_code(&server, &admin_token))
        .ok()
        .unwrap();
    let decision =
        |result: &str, password: &str| json!({"decision":result,"proof":{"password":password}});
    let denied = view_only.post(&open(&first), decision("approved", password));
    assert_eq!(code_of(&denied), Some("passkey_required"));
    let invite = browser.post(
        "/web/api/people",
        json!({"name":"Fixture member","admin":false}),
    );
    assert_eq!(invite.status, 200, "{}", invite.body);
    let link = invite.body["link"].as_str().unwrap();
    let joined = open_post(
        &server,
        "/join/password",
        json!({
            "code":link.rsplit('/').next().unwrap(),"password":"spare violet harvest phrase",
        }),
    );
    let member = password_browser(&server, &joined);
    assert_eq!(
        member
            .post(
                &open(&first),
                decision("approved", "spare violet harvest phrase")
            )
            .status,
        404
    );
    let member_id = member.get("/web/api/state").body["me"]["account_id"].clone();
    let (status, granted) = fleet(json!({
        "action":"grant","project":"approvals","member_account":member_id,
    }));
    assert_eq!(status, 200, "{granted}");
    let member_token = token(&server, "fixture-member");
    let member_fleet = |payload: Value| {
        post(
            server.address,
            "/v1/projects/fleet",
            &payload,
            Some(&member_token),
        )
    };
    let (status, attached) = member_fleet(json!({
        "action":"attach","project":"approvals","agent":"builder",
    }));
    assert_eq!(status, 200, "{attached}");
    let (status, registered) = member_fleet(json!({
        "action":"register","project":"approvals","role":"builder","harness":"codex",
        "repo":"fixture","worktree_path":"/fixture","branch":"main","resume_command":"postquay run codex",
    }));
    assert_eq!(status, 200, "{registered}");
    let (status, requested) = member_fleet(
        json!({"action":"mobility","project":"approvals","operation":{
            "kind":"approval_request","channel_id":channel,
            "fence":{"role":"builder","lease_epoch":1,"restore_epoch":registered["restore_epoch"]},
            "input":{"operation_id":uuid::Uuid::new_v4().to_string(),"action_class":"release",
                     "target":"fixture repository","scope":"builder's proposal","digest":"cd".repeat(32)},
        }}),
    );
    assert_eq!(status, 200, "{requested}");
    let owned = requested["request"]["request_id"].as_str().unwrap();
    assert_eq!(
        member
            .post(
                &open(owned),
                decision("approved", "spare violet harvest phrase")
            )
            .status,
        404
    );
    let no_csrf = send(
        agent()
            .post(&format!("{}{}", browser.origin, open(&first)))
            .set("origin", &browser.origin)
            .set("cookie", &browser.cookies()),
        Some(decision("approved", password)),
    );
    assert_eq!(no_csrf.status, 403);
    let wrong = browser.post(
        &open(&first),
        decision("approved", "invalid synthetic password"),
    );
    assert_eq!(code_of(&wrong), Some("wrong_password"));
    let approved = browser.post(&open(&first), decision("approved", password));
    assert_eq!(approved.status, 200, "{}", approved.body);
    assert_eq!(approved.body["result"], "approved");
    let rejected = browser.post(&open(&second), decision("rejected", password));
    assert_eq!(rejected.status, 200, "{}", rejected.body);
    assert_eq!(rejected.body["result"], "rejected");
    assert_ne!(approved.body["signature"], rejected.body["signature"]);
    assert_eq!(
        browser
            .post(&open(&second), decision("approved", password))
            .status,
        409
    );
    assert_eq!(browser.get(&open(&first)).body["decision"], approved.body);
    assert_eq!(browser.get(&open(&second)).body["decision"], rejected.body);
}

#[test]
fn fleet_cockpit_scopes_reads_and_guards_idempotent_operator_delivery() {
    const OTHER_ORG: &str = "00000000-0000-4000-8000-0000000000b2";
    let server = start_with(&[
        OrganisationSeed {
            id: ORG,
            name: "Primary fixture",
            admin: "sam",
        },
        OrganisationSeed {
            id: OTHER_ORG,
            name: "Other fixture",
            admin: "alex",
        },
    ]);
    let join = |name, org| {
        let joined = open_post(
            &server,
            "/join/password",
            json!({"code":invite(server.address,name,Some(org)),"password":"synthetic violet river phrase"}),
        );
        password_browser(&server, &joined)
    };
    let primary = join("sam", ORG);
    let other = join("alex", OTHER_ORG);
    let (status, exchange) = post(
        server.address,
        "/v1/auth/exchange",
        &json!({"invite":invite(server.address,"sam",Some(ORG)),"device":{"hostname_label":"fixture-laptop"}}),
        None,
    );
    assert_eq!(status, 200, "{exchange}");
    let access = exchange["access_token"].as_str().unwrap();
    let fleet = |payload: Value| {
        let (status, answer) = post(server.address, "/v1/projects/fleet", &payload, Some(access));
        assert_eq!(status, 200, "{answer}");
        answer
    };
    fleet(json!({"action":"create","project":"cockpit","agent":"build"}));
    let lease = fleet(json!({
        "action":"register","project":"cockpit","role":"build","harness":"codex",
        "repo":"fixture-repo","worktree_path":"/private/fixture-path","branch":"fixture-branch",
        "resume_command":"postquay run codex",
    }));
    fleet(
        json!({"action":"mobility","project":"cockpit","operation":{"kind":"topic_create","topic":"fixture-topic"}}),
    );
    fleet(json!({"action":"mobility","project":"cockpit","operation":{
        "kind":"topic_subscribe","topic":"fixture-topic",
        "fence":{"role":"build","lease_epoch":1,"restore_epoch":lease["restore_epoch"]},
    }}));

    let path = "/web/api/fleet/cockpit";
    let send_path = format!("{path}/send");
    assert_eq!(
        primary.get("/web/api/fleet").body["projects"],
        json!(["cockpit"])
    );
    assert_eq!(other.get("/web/api/fleet").body["projects"], json!([]));
    assert_eq!(other.get(path).status, 404);
    let view = primary.get(path);
    assert_eq!(view.status, 200, "{}", view.body);
    assert_eq!(view.body["can_send"], true);
    assert_eq!(view.body["roles"][0]["branch"], "fixture-branch");
    assert!(!view.body.to_string().contains("/private/fixture-path"));
    assert_eq!(view.body["topics"], json!(["fixture-topic"]));

    let command = |destination: Value, body: &str| {
        json!({
            "operation_id":uuid::Uuid::new_v4().to_string(), "destination":destination,
            "subject":"Operator fixture checkpoint", "body":body,
        })
    };
    let target = json!({"kind":"role","name":"build"});
    let direct = command(target.clone(), "Synthetic cockpit milestone.");
    let view_only = Browser::open(&server, &link_code(&server, access))
        .ok()
        .unwrap();
    assert_eq!(view_only.post(&send_path, direct.clone()).status, 403);
    assert_eq!(other.post(&send_path, direct.clone()).status, 404);
    let missing_csrf = send(
        agent()
            .post(&format!("{}{send_path}", primary.origin))
            .set("origin", &primary.origin)
            .set("cookie", &primary.cookies()),
        Some(direct.clone()),
    );
    assert_eq!(missing_csrf.status, 403);

    let sent = primary.post(&send_path, direct.clone());
    assert_eq!(sent.status, 200, "{}", sent.body);
    assert_eq!(sent.body["sent"], 1);
    let replay = primary.post(&send_path, direct.clone());
    assert_eq!(replay.body["replayed"], true, "{}", replay.body);
    assert_eq!(replay.body["message_ids"], sent.body["message_ids"]);
    let mut changed = direct;
    changed["body"] = json!("Different fixture milestone.");
    assert_eq!(primary.post(&send_path, changed).status, 409);
    for destination in [
        json!({"kind":"topic","name":"fixture-topic"}),
        json!({"kind":"broadcast"}),
    ] {
        let sent = primary.post(
            &send_path,
            command(destination, "Synthetic fixture audience."),
        );
        assert_eq!(sent.status, 200, "{}", sent.body);
        assert_eq!(sent.body["sent"], 1);
    }
    let secret = "AKIA1234567890TEST00";
    let blocked = primary.post(&send_path, command(target, secret));
    assert!(blocked.status >= 400, "{}", blocked.body);
    assert!(!blocked.body.to_string().contains(secret));
    let db = server.open_db();
    let stored: i64 = db
        .query_row(
            "SELECT count(*) FROM messages WHERE body LIKE '%' || ?1 || '%'",
            [secret],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored, 0);
    let fanouts: i64 = db
        .query_row(
            "SELECT count(*) FROM fleet_operator_send_receipts",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(fanouts, 3);
    let search = format!("{path}/search?query=milestone");
    let hits = primary.get(&search);
    assert_eq!(hits.status, 200, "{}", hits.body);
    assert!(
        hits.body
            .to_string()
            .contains("Operator fixture checkpoint")
    );
    assert_eq!(other.get(&search).status, 404);
    fleet(json!({
        "action":"register","project":"cockpit","role":"lead","harness":"claude",
        "repo":"fixture-coordinator","worktree_path":"/fixture/lead","branch":"main",
        "resume_command":"postquay run claude",
    }));
    fleet(json!({"action":"mobility","project":"cockpit","operation":{
        "kind":"configure","role":"lead","deputies":["build"],"heartbeat_seconds":120,
    }}));
    let promote = format!("{path}/promote");
    assert_eq!(
        primary
            .post(&promote, json!({"role":"build","expected_revision":1}))
            .status,
        409
    );
    db.execute(
        "UPDATE role_leases SET last_heartbeat_utc = '2000-01-01T00:00:00Z' WHERE role_name = 'lead'",
        [],
    ).unwrap();
    fleet(json!({"action":"view","project":"cockpit"}));
    let offline = primary.get(path).body;
    assert_eq!(offline["coordinator"]["status"], "offline", "{offline}");
    assert_eq!(offline["deputies"], json!(["build"]));
    let revision = offline["coordinator"]["coordinator_revision"]
        .as_i64()
        .unwrap();
    assert_eq!(
        primary
            .post(
                &promote,
                json!({"role":"build","expected_revision":revision - 1})
            )
            .status,
        409
    );
    let promoted = primary.post(
        &promote,
        json!({"role":"build","expected_revision":revision}),
    );
    assert_eq!(promoted.status, 200, "{}", promoted.body);
    assert_eq!(promoted.body["role"], "build");
    assert_eq!(promoted.body["coordinator_revision"], revision + 1);
}
