//! API keys: kept in Windows Credential Manager (service `WikiHelp`, one entry per key), never
//! in `settings.json`, the console or a log, and never sent back to the settings page whole.
//!
//! A saved key comes first; without one, the environment variable (`ANTHROPIC_API_KEY`,
//! `OPENAI_API_KEY`) is used, as during development.
//!
//! A pasted key is trimmed and checked before it is saved (each provider's free "list models"
//! request): it works, it is rejected (401/403; not saved), or it could not be checked because
//! the PC is offline (saved anyway, marked "not checked", and checked again the next time
//! Settings opens). An OpenAI key restricted to some endpoints may be refused only for listing
//! models; it is saved, marked "can't check". Any other failure is shown and the key is not
//! saved.

use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use wikihelp_core::Error;

use crate::status::Tone;

/// Service name of the credential entries.
pub const SERVICE: &str = "WikiHelp";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Claude,
    OpenAi,
}

impl Provider {
    pub const ALL: [Provider; 2] = [Provider::Claude, Provider::OpenAi];

    /// The environment variable used when no key is saved.
    pub fn env_var(self) -> &'static str {
        match self {
            Self::Claude => answer::API_KEY_ENV,
            Self::OpenAi => voice::tts::API_KEY_ENV,
        }
    }

    /// The credential entry's user name (Windows shows it as `<entry>.WikiHelp`).
    fn entry(self) -> &'static str {
        match self {
            Self::Claude => "claude-api-key",
            Self::OpenAi => "openai-api-key",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Self::Claude => 0,
            Self::OpenAi => 1,
        }
    }
}

/// Where keys are saved. The app uses [`CredentialStore`]; tests use a map in memory.
pub trait KeyStore: Send + Sync {
    /// The saved key, if there is one.
    fn get(&self, provider: Provider) -> Result<Option<String>, String>;
    fn set(&self, provider: Provider, key: &str) -> Result<(), String>;
    /// Removes the saved key; nothing saved is not an error.
    fn delete(&self, provider: Provider) -> Result<(), String>;
}

/// Windows Credential Manager, through the `keyring` crate.
pub struct CredentialStore;

impl CredentialStore {
    fn entry(provider: Provider) -> Result<keyring::Entry, String> {
        keyring::Entry::new(SERVICE, provider.entry()).map_err(|e| e.to_string())
    }
}

impl KeyStore for CredentialStore {
    fn get(&self, provider: Provider) -> Result<Option<String>, String> {
        match Self::entry(provider)?.get_password() {
            Ok(key) => Ok(Some(key).filter(|k| !k.trim().is_empty())),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn set(&self, provider: Provider, key: &str) -> Result<(), String> {
        Self::entry(provider)?
            .set_password(key)
            .map_err(|e| e.to_string())
    }

    fn delete(&self, provider: Provider) -> Result<(), String> {
        match Self::entry(provider)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// The key for display: its first few characters, "…", and its last four (`sk-ant-…a1b2`).
/// Short keys show less, so a display never gives away most of a key.
pub fn mask(key: &str) -> String {
    let chars: Vec<char> = key.trim().chars().collect();
    let (head, tail) = match chars.len() {
        n if n >= 20 => (7, 4),
        n if n >= 12 => (3, 4),
        n if n >= 6 => (0, 2),
        _ => (0, 0),
    };
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{start}…{end}")
}

/// Where the key in use comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KeySource {
    Saved,
    Environment,
    None,
}

/// The key to use for `provider`: the saved one, else the environment variable's. A
/// credential store that can't be read counts as nothing saved (said on the console, without
/// the key).
pub fn resolve(
    store: &dyn KeyStore,
    provider: Provider,
    env: &dyn Fn(&str) -> Option<String>,
) -> (Option<String>, KeySource) {
    let saved = store.get(provider).unwrap_or_else(|e| {
        eprintln!(
            "keys: couldn't read the saved {} key: {e}",
            provider.env_var()
        );
        None
    });
    if let Some(key) = saved {
        return (Some(key), KeySource::Saved);
    }
    match env(provider.env_var()).filter(|k| !k.trim().is_empty()) {
        Some(key) => (Some(key), KeySource::Environment),
        None => (None, KeySource::None),
    }
}

/// The process environment.
pub fn process_env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Checks a key with its provider without saving it or changing the key in use.
#[async_trait]
pub trait KeyChecker: Send + Sync {
    async fn check(&self, provider: Provider, key: &str) -> wikihelp_core::Result<()>;
}

/// How the check of a key went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    Works,
    /// The provider refused it (401 or 403).
    Rejected,
    /// Could not reach the provider.
    Offline,
    /// An OpenAI key restricted to some endpoints: refused for listing models only ("Missing
    /// scopes: api.model.read", "insufficient permissions"). It may well work for speech.
    CantListModels,
    /// Anything else, with its text.
    Failed(String),
}

pub fn judge(provider: Provider, result: &wikihelp_core::Result<()>) -> Checked {
    match result {
        Ok(()) => Checked::Works,
        Err(Error::Api {
            status: 401 | 403,
            message,
            ..
        }) if provider == Provider::OpenAi && lacks_permission(message) => Checked::CantListModels,
        Err(Error::Api {
            status: 401 | 403, ..
        }) => Checked::Rejected,
        Err(Error::Offline(_)) => Checked::Offline,
        Err(e) => Checked::Failed(e.to_string()),
    }
}

/// OpenAI's wording for a key that is valid but not allowed this request.
fn lacks_permission(message: &str) -> bool {
    let message = message.to_ascii_lowercase();
    message.contains("missing scopes") || message.contains("insufficient permission")
}

/// What is known about a saved key that hasn't been shown to work. Not secret: kept in a small
/// file next to `settings.json` (see [`Marks`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    /// Saved while offline. Checked again the next time Settings opens.
    NotChecked,
    /// The key can't list models, so it can't be checked that way (not tried again).
    CantCheck,
    /// Saved while offline, and refused when it was checked later.
    Rejected,
}

/// What Save did with a pasted key, and what the page shows next to it.
pub struct Saved {
    /// The trimmed key, when it was saved: apply it to the running client.
    pub key: Option<String>,
    /// For a saved key that wasn't shown to work.
    pub mark: Option<Mark>,
    pub message: String,
    pub tone: Tone,
}

/// Trims, checks and (if it works, or can't be checked) saves a pasted key.
pub async fn save_key(
    provider: Provider,
    pasted: &str,
    checker: &dyn KeyChecker,
    store: &dyn KeyStore,
) -> Saved {
    let refused = |message: String| Saved {
        key: None,
        mark: None,
        message,
        tone: Tone::Error,
    };
    let key = pasted.trim();
    if key.is_empty() {
        return refused("Paste a key first.".into());
    }
    if key.chars().any(char::is_whitespace) {
        return refused("That doesn't look like a key: it has spaces or line breaks in it.".into());
    }
    let (message, tone, mark) = match judge(provider, &checker.check(provider, key).await) {
        Checked::Works => ("Key works", Tone::Ok, None),
        Checked::Offline => (
            "Offline: couldn't check",
            Tone::Warning,
            Some(Mark::NotChecked),
        ),
        Checked::CantListModels => (
            "Saved; couldn't check (this key can't list models)",
            Tone::Warning,
            Some(Mark::CantCheck),
        ),
        Checked::Rejected => return refused("Key rejected".into()),
        Checked::Failed(text) => return refused(text),
    };
    if let Err(e) = store.set(provider, key) {
        return refused(format!("Couldn't save the key: {e}"));
    }
    Saved {
        key: Some(key.to_string()),
        mark,
        message: message.into(),
        tone,
    }
}

/// The mark a later check (Settings opening) gives a key saved while offline: `None` once it
/// works. Still offline, or another failure: still not checked.
pub fn mark_after_check(checked: &Checked) -> Option<Mark> {
    match checked {
        Checked::Works => None,
        Checked::Rejected => Some(Mark::Rejected),
        Checked::CantListModels => Some(Mark::CantCheck),
        Checked::Offline | Checked::Failed(_) => Some(Mark::NotChecked),
    }
}

/// The marks of both keys, kept in a file (`key-checks.json` next to `settings.json`) so a
/// key saved offline is still "not checked" after a restart.
pub struct Marks {
    /// `None`: kept in memory only (no config folder).
    path: Option<PathBuf>,
    marks: Mutex<[Option<Mark>; 2]>,
}

#[derive(Default, Serialize, Deserialize)]
struct MarksFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude: Option<Mark>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    open_ai: Option<Mark>,
}

/// File name of [`Marks`], next to `settings.json`.
pub const MARKS_FILE: &str = "key-checks.json";

impl Marks {
    /// Reads the file at `path`; missing or unreadable means no marks.
    pub fn load(path: Option<PathBuf>) -> Self {
        let file = path
            .as_deref()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|bytes| {
                serde_json::from_slice::<MarksFile>(&bytes)
                    .map_err(|e| eprintln!("keys: ignoring {MARKS_FILE}: {e}"))
                    .ok()
            })
            .unwrap_or_default();
        Self {
            path,
            marks: Mutex::new([file.claude, file.open_ai]),
        }
    }

    pub fn get(&self, provider: Provider) -> Option<Mark> {
        self.lock()[provider.index()]
    }

    /// Changes one mark and writes the file (a failure is said on the console).
    pub fn set(&self, provider: Provider, mark: Option<Mark>) {
        let mut marks = self.lock();
        if marks[provider.index()] == mark {
            return;
        }
        marks[provider.index()] = mark;
        let Some(path) = &self.path else {
            return;
        };
        let file = MarksFile {
            claude: marks[0],
            open_ai: marks[1],
        };
        let written = serde_json::to_vec_pretty(&file)
            .map_err(|e| e.to_string())
            .and_then(|json| {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
                }
                std::fs::write(path, json).map_err(|e| e.to_string())
            });
        if let Err(e) = written {
            eprintln!("keys: couldn't write {}: {e}", path.display());
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, [Option<Mark>; 2]> {
        self.marks.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[cfg(test)]
pub mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Mutex;

    use answer::{ClaudeConfig, HttpClaude};
    use voice::{OpenAiTts, TtsConfig};

    use super::*;

    /// Keys in memory; `fail` makes every write fail.
    #[derive(Default)]
    pub struct MemoryStore {
        pub keys: Mutex<HashMap<&'static str, String>>,
        pub fail: bool,
    }

    impl KeyStore for MemoryStore {
        fn get(&self, provider: Provider) -> Result<Option<String>, String> {
            Ok(self.keys.lock().unwrap().get(provider.entry()).cloned())
        }
        fn set(&self, provider: Provider, key: &str) -> Result<(), String> {
            if self.fail {
                return Err("access denied".into());
            }
            self.keys
                .lock()
                .unwrap()
                .insert(provider.entry(), key.to_string());
            Ok(())
        }
        fn delete(&self, provider: Provider) -> Result<(), String> {
            self.keys.lock().unwrap().remove(provider.entry());
            Ok(())
        }
    }

    /// Answers every check with a copy of the same result.
    struct Fake(fn() -> wikihelp_core::Result<()>);

    #[async_trait]
    impl KeyChecker for Fake {
        async fn check(&self, _: Provider, key: &str) -> wikihelp_core::Result<()> {
            assert_eq!(key, key.trim(), "checked trimmed");
            (self.0)()
        }
    }

    fn api(status: u16) -> wikihelp_core::Result<()> {
        Err(Error::Api {
            service: "Claude",
            status,
            message: "nope".into(),
        })
    }

    #[test]
    fn masks_show_only_the_ends() {
        assert_eq!(
            mask("sk-ant-api03-abcdefghijklmnopqrstuvwxyz-a1b2"),
            "sk-ant-…a1b2"
        );
        assert_eq!(mask("  sk-proj-0123456789abcdefWXYZ \n"), "sk-proj…WXYZ");
        assert_eq!(mask("abcdefghijkl"), "abc…ijkl");
        assert_eq!(mask("abcdef"), "…ef");
        assert_eq!(mask("abc"), "…");
        assert_eq!(mask(""), "…");
    }

    #[test]
    fn a_saved_key_comes_before_the_environment() {
        let store = MemoryStore::default();
        let env = |name: &str| (name == "ANTHROPIC_API_KEY").then(|| "from-env".to_string());
        assert_eq!(
            resolve(&store, Provider::Claude, &env),
            (Some("from-env".into()), KeySource::Environment)
        );
        assert_eq!(
            resolve(&store, Provider::OpenAi, &env),
            (None, KeySource::None)
        );
        store.set(Provider::Claude, "saved").unwrap();
        assert_eq!(
            resolve(&store, Provider::Claude, &env),
            (Some("saved".into()), KeySource::Saved)
        );
        // A blank variable is no key.
        let blank = |_: &str| Some("  ".to_string());
        assert_eq!(
            resolve(&store, Provider::OpenAi, &blank),
            (None, KeySource::None)
        );
    }

    /// OpenAI's answers to `GET /v1/models` for a restricted project key, as `voice` reports them.
    const MISSING_SCOPES: &str = "You have insufficient permissions for this operation. Missing \
                                  scopes: api.model.read. Check that you have the correct role in \
                                  your organization or project.";
    const INSUFFICIENT: &str =
        "insufficient_permissions: Insufficient permissions for this request.";

    fn openai(status: u16, message: &str) -> wikihelp_core::Result<()> {
        Err(Error::Api {
            service: "OpenAI",
            status,
            message: message.into(),
        })
    }

    #[test]
    fn check_results_map_to_what_the_page_says() {
        for p in Provider::ALL {
            assert_eq!(judge(p, &Ok(())), Checked::Works);
            assert_eq!(judge(p, &api(401)), Checked::Rejected);
            assert_eq!(judge(p, &api(403)), Checked::Rejected);
            assert_eq!(
                judge(p, &Err(Error::Offline("dns".into()))),
                Checked::Offline
            );
            assert_eq!(
                judge(p, &api(500)),
                Checked::Failed("Claude API error 500: nope".into())
            );
        }
        // A restricted OpenAI key: refused for listing models only.
        for (status, message) in [(401, MISSING_SCOPES), (403, INSUFFICIENT)] {
            assert_eq!(
                judge(Provider::OpenAi, &openai(status, message)),
                Checked::CantListModels,
                "{message}"
            );
        }
        // A plain wrong key is still rejected.
        let invalid = "invalid_api_key: Incorrect API key provided: sk-abc. You can find your \
                       API key at https://platform.openai.com/account/api-keys.";
        assert_eq!(
            judge(Provider::OpenAi, &openai(401, invalid)),
            Checked::Rejected
        );
        // A later check of a key saved offline.
        assert_eq!(mark_after_check(&Checked::Works), None);
        assert_eq!(mark_after_check(&Checked::Rejected), Some(Mark::Rejected));
        assert_eq!(
            mark_after_check(&Checked::CantListModels),
            Some(Mark::CantCheck)
        );
        assert_eq!(mark_after_check(&Checked::Offline), Some(Mark::NotChecked));
    }

    #[tokio::test]
    async fn a_restricted_openai_key_is_saved_as_not_checkable() {
        struct Restricted(&'static str);
        #[async_trait]
        impl KeyChecker for Restricted {
            async fn check(&self, _: Provider, _: &str) -> wikihelp_core::Result<()> {
                openai(401, self.0)
            }
        }
        for message in [MISSING_SCOPES, INSUFFICIENT] {
            let store = MemoryStore::default();
            let saved = save_key(Provider::OpenAi, "sk-proj-x", &Restricted(message), &store).await;
            assert_eq!(saved.key.as_deref(), Some("sk-proj-x"));
            assert_eq!(saved.mark, Some(Mark::CantCheck));
            assert_eq!(
                (saved.message.as_str(), saved.tone),
                (
                    "Saved; couldn't check (this key can't list models)",
                    Tone::Warning
                )
            );
            assert_eq!(
                store.get(Provider::OpenAi).unwrap().as_deref(),
                Some("sk-proj-x")
            );
        }
    }

    #[test]
    fn marks_survive_a_restart_in_their_own_file() {
        let dir = crate::services::tests::temp_dir("key-marks");
        let path = dir.join("config").join(MARKS_FILE);
        let marks = Marks::load(Some(path.clone()));
        assert_eq!(marks.get(Provider::Claude), None);
        marks.set(Provider::Claude, Some(Mark::NotChecked));
        marks.set(Provider::OpenAi, Some(Mark::CantCheck));
        let again = Marks::load(Some(path.clone()));
        assert_eq!(again.get(Provider::Claude), Some(Mark::NotChecked));
        assert_eq!(again.get(Provider::OpenAi), Some(Mark::CantCheck));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sk-"), "never a key: {text}");
        again.set(Provider::Claude, None);
        assert_eq!(Marks::load(Some(path.clone())).get(Provider::Claude), None);
        // A file that isn't one is ignored.
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(Marks::load(Some(path)).get(Provider::OpenAi), None);
        // No config folder: in memory only.
        let memory = Marks::load(None);
        memory.set(Provider::OpenAi, Some(Mark::Rejected));
        assert_eq!(memory.get(Provider::OpenAi), Some(Mark::Rejected));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_working_key_is_trimmed_and_saved() {
        let store = MemoryStore::default();
        let saved = save_key(
            Provider::Claude,
            "  sk-ant-good \r\n",
            &Fake(|| Ok(())),
            &store,
        )
        .await;
        assert_eq!(saved.key.as_deref(), Some("sk-ant-good"));
        assert_eq!(
            (saved.message.as_str(), saved.tone),
            ("Key works", Tone::Ok)
        );
        assert_eq!(saved.mark, None);
        assert_eq!(
            store.get(Provider::Claude).unwrap().as_deref(),
            Some("sk-ant-good")
        );
    }

    #[tokio::test]
    async fn a_rejected_key_or_another_error_is_not_saved() {
        let store = MemoryStore::default();
        for (check, message) in [
            (Fake(|| api(401)), "Key rejected"),
            (Fake(|| api(403)), "Key rejected"),
            (Fake(|| api(429)), "Claude API error 429: nope"),
        ] {
            let saved = save_key(Provider::OpenAi, "sk-x", &check, &store).await;
            assert_eq!(saved.key, None);
            assert_eq!((saved.message.as_str(), saved.tone), (message, Tone::Error));
        }
        assert_eq!(store.get(Provider::OpenAi).unwrap(), None);

        // Nothing to check: nothing is sent.
        let never = Fake(|| panic!("not checked"));
        for pasted in ["", "  \n", "sk one"] {
            let saved = save_key(Provider::Claude, pasted, &never, &store).await;
            assert_eq!((saved.key, saved.tone), (None, Tone::Error), "{pasted:?}");
        }
    }

    #[tokio::test]
    async fn offline_the_key_is_saved_but_marked_not_checked() {
        let store = MemoryStore::default();
        let offline = Fake(|| Err(Error::Offline("no route".into())));
        let saved = save_key(Provider::Claude, "sk-ant-x", &offline, &store).await;
        assert_eq!(saved.key.as_deref(), Some("sk-ant-x"));
        assert_eq!(saved.mark, Some(Mark::NotChecked));
        assert_eq!(
            (saved.message.as_str(), saved.tone),
            ("Offline: couldn't check", Tone::Warning)
        );
    }

    #[tokio::test]
    async fn a_store_that_cant_save_says_so() {
        let store = MemoryStore {
            fail: true,
            ..MemoryStore::default()
        };
        let saved = save_key(Provider::Claude, "sk-ant-x", &Fake(|| Ok(())), &store).await;
        assert_eq!(saved.key, None);
        assert_eq!(saved.message, "Couldn't save the key: access denied");
    }

    /// The real clients, pointed at this machine: a local server that answers once with
    /// `status`, or a closed port (offline). Nothing leaves the PC.
    struct Clients {
        claude: HttpClaude,
        openai: OpenAiTts,
    }

    #[async_trait]
    impl KeyChecker for Clients {
        async fn check(&self, provider: Provider, key: &str) -> wikihelp_core::Result<()> {
            match provider {
                Provider::Claude => self.claude.check_key(key).await,
                Provider::OpenAi => self.openai.check_key(key).await,
            }
        }
    }

    fn clients(base_url: &str) -> Clients {
        Clients {
            claude: HttpClaude::new(
                ClaudeConfig {
                    base_url: base_url.into(),
                    ..ClaudeConfig::default()
                },
                None,
            )
            .unwrap(),
            openai: OpenAiTts::new(
                TtsConfig {
                    base_url: base_url.into(),
                    ..TtsConfig::default()
                },
                None,
            )
            .unwrap(),
        }
    }

    /// A local server that answers one request with `status` and a JSON error body.
    fn answer_once(status: &'static str) -> String {
        answer_once_with(
            status,
            r#"{"error":{"type":"authentication_error","message":"invalid key"}}"#,
        )
    }

    fn answer_once_with(status: &'static str, body: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
                 Connection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).unwrap();
        });
        url
    }

    #[tokio::test]
    async fn the_real_clients_report_a_rejected_key_and_offline() {
        for provider in Provider::ALL {
            let store = MemoryStore::default();
            let rejected = clients(&answer_once("401 Unauthorized"));
            let saved = save_key(provider, "sk-wrong", &rejected, &store).await;
            assert_eq!(saved.message, "Key rejected", "{provider:?}");
            assert_eq!(store.get(provider).unwrap(), None);

            let ok = clients(&answer_once("200 OK"));
            let saved = save_key(provider, "sk-right", &ok, &store).await;
            assert_eq!(saved.message, "Key works", "{provider:?}");

            // A port nothing listens on: the request can't be sent.
            let offline = clients(&crate::services::tests::closed_port_url());
            let saved = save_key(provider, "sk-later", &offline, &store).await;
            assert_eq!(saved.message, "Offline: couldn't check", "{provider:?}");
            assert_eq!(store.get(provider).unwrap().as_deref(), Some("sk-later"));
        }
    }

    #[tokio::test]
    async fn the_real_openai_client_tells_a_restricted_key_from_a_wrong_one() {
        // OpenAI's error bodies for `GET /v1/models`.
        let restricted = r#"{"error":{"message":"You have insufficient permissions for this operation. Missing scopes: api.model.read. Check that you have the correct role in your organization or project, and if you're using a restricted API key, that it has the necessary scopes.","type":"invalid_request_error","param":null,"code":null}}"#;
        let forbidden = r#"{"error":{"message":"Insufficient permissions for this request.","type":"invalid_request_error","code":"insufficient_permissions"}}"#;
        let wrong = r#"{"error":{"message":"Incorrect API key provided: sk-wrong.","type":"invalid_request_error","param":null,"code":"invalid_api_key"}}"#;
        for (status, body, message) in [
            (
                "401 Unauthorized",
                restricted,
                "Saved; couldn't check (this key can't list models)",
            ),
            (
                "403 Forbidden",
                forbidden,
                "Saved; couldn't check (this key can't list models)",
            ),
            ("401 Unauthorized", wrong, "Key rejected"),
        ] {
            let store = MemoryStore::default();
            let checker = clients(&answer_once_with(status, body));
            let saved = save_key(Provider::OpenAi, "sk-proj-x", &checker, &store).await;
            assert_eq!(saved.message, message, "{body}");
            assert_eq!(
                store.get(Provider::OpenAi).unwrap().is_some(),
                message != "Key rejected"
            );
        }
    }
}
