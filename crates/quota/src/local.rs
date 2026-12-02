//! Antigravity's own language server, which knows both Gemini limits of the account Antigravity
//! is signed in with.
//!
//! While Antigravity runs, its language server listens on `127.0.0.1` and leaves a discovery file
//! `hub_<port>.json` (its port and a CSRF token) in `%USERPROFILE%\.gemini\antigravity\daemon`.
//! Its `GetUserStatus` names the signed-in account and its `RetrieveUserQuotaSummary` is the
//! summary Antigravity shows under View Usage. Nothing leaves the computer.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use jiff::{SignedDuration, Timestamp};
use kernel::{Secret, json};
use reqwest::header::CONTENT_TYPE;
use serde_json::Value;

use crate::model::QuotaGroup;
use crate::parse;

/// The language server's Connect service.
const SERVICE: &str = "exa.language_server_pb.LanguageServerService";

/// How many of the newest discovery files are tried: Antigravity leaves old ones behind.
const NEWEST: usize = 6;

/// A reading is reused this long, so one refresh of every account asks once.
const KEEP: SignedDuration = SignedDuration::from_secs(30);

/// The limit for each request to the language server.
const TIMEOUT: Duration = Duration::from_secs(3);

/// What Antigravity's language server knows of the account it is signed in with.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalQuota {
    /// The signed-in account's email.
    pub email: String,
    /// Its Gemini group, when the server has one.
    pub gemini: Option<QuotaGroup>,
}

impl LocalQuota {
    /// The Gemini group, when this is the account with `email` (case-insensitive).
    #[must_use]
    pub fn gemini_of(&self, email: Option<&str>) -> Option<&QuotaGroup> {
        email.filter(|email| email.eq_ignore_ascii_case(&self.email)).and(self.gemini.as_ref())
    }
}

/// One discovery file.
struct Hub {
    port: u16,
    csrf: Secret,
}

/// The discovery file at `path`, when it names a port and a token.
fn hub(path: &Path) -> Option<Hub> {
    let value: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let port = u16::try_from(json::get(&value, "httpPort")?.as_u64()?).ok()?;
    let csrf = json::text(&value, "csrfToken").filter(|token| !token.is_empty())?;
    Some(Hub { port, csrf: Secret::new(csrf) })
}

/// The newest usable discovery files in `folder`, newest first.
fn newest_hubs(folder: &Path) -> Vec<Hub> {
    let Ok(entries) = std::fs::read_dir(folder) else { return Vec::new() };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|entry| {
            let path = entry.path();
            let json =
                path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("json"));
            json && entry.file_name().to_string_lossy().to_ascii_lowercase().starts_with("hub_")
        })
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.path())))
        .collect();
    files.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    files.into_iter().filter_map(|(_, path)| hub(&path)).take(NEWEST).collect()
}

/// Asks Antigravity's language server, at most once every 30 seconds.
#[derive(Debug)]
pub struct LocalServer {
    folder: Option<PathBuf>,
    http: Option<reqwest::Client>,
    last: tokio::sync::Mutex<Option<(Timestamp, Option<LocalQuota>)>>,
}

impl LocalServer {
    /// The server whose discovery files are in `folder`; `None` never asks.
    #[must_use]
    pub fn new(folder: Option<PathBuf>) -> Self {
        // Straight to 127.0.0.1, never through a proxy.
        let http = reqwest::Client::builder().no_proxy().timeout(TIMEOUT).build().ok();
        Self { folder, http, last: tokio::sync::Mutex::new(None) }
    }

    /// What the language server knows at `now`, or `None` when no server answers.
    pub async fn read(&self, now: Timestamp) -> Option<LocalQuota> {
        let (folder, http) = (self.folder.as_deref()?, self.http.as_ref()?);
        let mut last = self.last.lock().await;
        if let Some((at, known)) = last.as_ref()
            && *at <= now
            && now.duration_since(*at) < KEEP
        {
            return known.clone();
        }
        let mut known = None;
        for hub in newest_hubs(folder) {
            known = ask(http, &hub).await;
            if known.is_some() {
                break;
            }
        }
        *last = Some((now, known.clone()));
        known
    }
}

async fn ask(http: &reqwest::Client, hub: &Hub) -> Option<LocalQuota> {
    let status = call(http, hub, "GetUserStatus").await?;
    let email = json::get(&status, "userStatus")
        .and_then(|user| json::text(user, "email"))
        .filter(|email| !email.is_empty())?;
    let gemini = call(http, hub, "RetrieveUserQuotaSummary")
        .await
        .and_then(|summary| json::get(&summary, "response").map(parse::summary))
        .and_then(|groups| groups.into_iter().find(QuotaGroup::is_gemini));
    tracing::debug!(found = gemini.is_some(), "Antigravity's language server answered");
    Some(LocalQuota { email, gemini })
}

async fn call(http: &reqwest::Client, hub: &Hub, method: &str) -> Option<Value> {
    let response = http
        .post(format!("http://127.0.0.1:{}/{SERVICE}/{method}", hub.port))
        .header(CONTENT_TYPE, "application/json")
        .header("Connect-Protocol-Version", "1")
        .header("X-Codeium-Csrf-Token", hub.csrf.expose())
        .body("{}")
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    serde_json::from_slice(&response.bytes().await.ok()?).ok()
}

#[cfg(test)]
mod tests {
    use std::fs::File;

    use serde_json::json;
    use wiremock::matchers::{body_string, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const NOW: &str = "2026-12-02T15:00:00Z";

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn write_hub(folder: &Path, name: &str, body: &Value, age_secs: u64) {
        let file = folder.join(name);
        std::fs::write(&file, body.to_string()).unwrap();
        let modified = SystemTime::now() - Duration::from_secs(age_secs);
        File::options().write(true).open(&file).unwrap().set_modified(modified).unwrap();
    }

    fn hub_body(port: u16, token: &str) -> Value {
        json!({ "pid": 1, "httpPort": port, "httpsPort": 1, "lsVersion": "2.37.0", "csrfToken": token })
    }

    async fn answer(server: &MockServer, rpc: &str, token: &str, status: u16, body: Value) {
        Mock::given(method("POST"))
            .and(path(format!("/{SERVICE}/{rpc}")))
            .and(header("x-codeium-csrf-token", token))
            .and(header("connect-protocol-version", "1"))
            .and(header("content-type", "application/json"))
            .and(body_string("{}"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    fn summary() -> Value {
        json!({ "response": { "groups": [
            { "displayName": "Gemini Models", "description": "Gemini 4", "buckets": [
                { "bucketId": "gemini-weekly", "window": "weekly", "remainingFraction": 0.908_689_1,
                  "resetTime": "2026-12-09T13:49:47Z" },
                { "bucketId": "gemini-5h", "window": "5h", "remainingFraction": 0.663_472,
                  "resetTime": "2026-12-02T18:49:47Z" },
            ]},
            { "displayName": "Claude and GPT models", "buckets": [
                { "bucketId": "3p-weekly", "window": "weekly", "remainingFraction": 1 },
            ]},
        ]}})
    }

    fn status(email: &str) -> Value {
        json!({ "userStatus": { "name": "someone", "email": email, "planStatus": {} } })
    }

    #[tokio::test]
    async fn reads_the_signed_in_accounts_gemini_group() {
        let server = MockServer::start().await;
        answer(&server, "GetUserStatus", "token-1", 200, status("Work@Example.com")).await;
        answer(&server, "RetrieveUserQuotaSummary", "token-1", 200, summary()).await;
        let folder = tempfile::tempdir().unwrap();
        write_hub(folder.path(), "hub_1.json", &hub_body(server.address().port(), "token-1"), 0);

        let local = LocalServer::new(Some(folder.path().to_path_buf()));
        let quota = local.read(at(NOW)).await.unwrap();
        assert_eq!(quota.email, "Work@Example.com");
        let gemini = quota.gemini_of(Some("work@example.com")).unwrap();
        assert_eq!(gemini.name, "Gemini Models");
        assert_eq!(gemini.bucket("5h").unwrap().fraction, 0.663_472);
        assert_eq!(gemini.bucket("weekly").unwrap().reset, Some(at("2026-12-09T13:49:47Z")));
        assert!(quota.gemini_of(Some("other@example.com")).is_none(), "another account");
        assert!(quota.gemini_of(None).is_none());
    }

    #[tokio::test]
    async fn a_reading_is_reused_for_thirty_seconds() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(format!("/{SERVICE}/GetUserStatus")))
            .respond_with(ResponseTemplate::new(200).set_body_json(status("a@example.com")))
            .expect(3)
            .mount(&server)
            .await;
        answer(&server, "RetrieveUserQuotaSummary", "t", 200, summary()).await;
        let folder = tempfile::tempdir().unwrap();
        write_hub(folder.path(), "hub_9.json", &hub_body(server.address().port(), "t"), 0);

        let local = LocalServer::new(Some(folder.path().to_path_buf()));
        assert!(local.read(at(NOW)).await.is_some());
        assert!(local.read(at("2026-12-02T15:00:29Z")).await.is_some(), "from the last reading");
        assert!(local.read(at("2026-12-02T15:00:30Z")).await.is_some(), "asked again");
        assert!(local.read(at("2026-12-02T14:00:00Z")).await.is_some(), "a clock that went back");
    }

    #[tokio::test]
    async fn the_newest_answering_server_wins() {
        let old = MockServer::start().await;
        answer(&old, "GetUserStatus", "old", 200, status("old@example.com")).await;
        let new = MockServer::start().await;
        answer(&new, "GetUserStatus", "new", 200, status("new@example.com")).await;
        let broken = MockServer::start().await;
        answer(&broken, "GetUserStatus", "broken", 500, json!({})).await;
        let nameless = MockServer::start().await;
        answer(&nameless, "GetUserStatus", "nameless", 200, json!({ "userStatus": {} })).await;

        let folder = tempfile::tempdir().unwrap();
        write_hub(folder.path(), "hub_1.json", &hub_body(old.address().port(), "old"), 300);
        write_hub(folder.path(), "hub_2.json", &hub_body(new.address().port(), "new"), 200);
        write_hub(folder.path(), "hub_3.json", &hub_body(broken.address().port(), "broken"), 100);
        write_hub(
            folder.path(),
            "HUB_4.JSON",
            &hub_body(nameless.address().port(), "nameless"),
            50,
        );
        write_hub(folder.path(), "hub_5.json", &json!({ "httpPort": 70000, "csrfToken": "x" }), 40);
        write_hub(folder.path(), "hub_6.json", &json!({ "httpPort": 1, "csrfToken": "" }), 30);
        write_hub(folder.path(), "hub_7.json", &json!("not an object"), 20);
        std::fs::write(folder.path().join("hub_8.json"), "{ not json").unwrap();
        write_hub(folder.path(), "other.json", &hub_body(old.address().port(), "old"), 0);

        let local = LocalServer::new(Some(folder.path().to_path_buf()));
        let quota = local.read(at(NOW)).await.unwrap();
        assert_eq!(quota.email, "new@example.com");
        assert_eq!(quota.gemini, None, "its summary did not answer");
    }

    #[tokio::test]
    async fn only_the_six_newest_files_are_tried() {
        let server = MockServer::start().await;
        answer(&server, "GetUserStatus", "t", 200, status("a@example.com")).await;
        let gone = MockServer::start().await;
        let folder = tempfile::tempdir().unwrap();
        write_hub(folder.path(), "hub_0.json", &hub_body(server.address().port(), "t"), 900);
        for n in 1..=6 {
            let body = hub_body(gone.address().port(), "t");
            write_hub(folder.path(), &format!("hub_{n}.json"), &body, 100 - n);
        }
        let local = LocalServer::new(Some(folder.path().to_path_buf()));
        assert_eq!(local.read(at(NOW)).await, None);
    }

    #[tokio::test]
    async fn without_a_folder_or_a_server_nothing_is_known() {
        assert_eq!(LocalServer::new(None).read(at(NOW)).await, None);
        let missing = tempfile::tempdir().unwrap().path().join("missing");
        assert_eq!(LocalServer::new(Some(missing)).read(at(NOW)).await, None);

        let summary_without_gemini = MockServer::start().await;
        answer(&summary_without_gemini, "GetUserStatus", "t", 200, status("a@example.com")).await;
        answer(
            &summary_without_gemini,
            "RetrieveUserQuotaSummary",
            "t",
            200,
            json!({ "response": {} }),
        )
        .await;
        let folder = tempfile::tempdir().unwrap();
        write_hub(
            folder.path(),
            "hub_1.json",
            &hub_body(summary_without_gemini.address().port(), "t"),
            0,
        );
        let quota =
            LocalServer::new(Some(folder.path().to_path_buf())).read(at(NOW)).await.unwrap();
        assert_eq!(quota, LocalQuota { email: "a@example.com".into(), gemini: None });
    }
}
