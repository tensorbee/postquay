//! The web app's HTTP surface against the real `postquay serve` binary: the
//! pages, the sign-in link behind `postquay web`, and what a browser may not
//! do. Passkeys need an authenticator, so their rules are unit tests in
//! `server::web`. No real browser, keyring or user data is involved.

mod support;

use serde_json::{Value, json};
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
    let database = rusqlite::Connection::open(server.database()).expect("database");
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
    let busy = rusqlite::Connection::open(server.database()).expect("database");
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
    let busy = rusqlite::Connection::open(server.database()).expect("database");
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
