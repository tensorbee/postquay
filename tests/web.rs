//! The web app's HTTP surface against the real `postquay serve` binary: the
//! pages, the sign-in link behind `postquay web`, and what a browser may not
//! do. Passkeys need an authenticator, so their rules are unit tests in
//! `server::web`. No real browser, keyring or user data is involved.

mod support;

use serde_json::{Value, json};
use support::server::{
    OrganisationSeed, TestServer, agent, config_text, invite, operator, post, private_tempdir,
    wait_until_ready,
};

const ORG: &str = "00000000-0000-4000-8000-0000000000a1";

fn start() -> TestServer {
    let directory = private_tempdir();
    let config = directory.path().join("server.toml");
    let seeds = [OrganisationSeed {
        id: ORG,
        name: "Synthetic",
        admin: "sam",
    }];
    // With no public address set, a browser may use the address it reached.
    let text: String = config_text(directory.path(), "127.0.0.1:0", &seeds)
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
        send(
            agent()
                .post(&format!("{}{path}", self.origin))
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
