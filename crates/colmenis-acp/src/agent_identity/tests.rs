use super::*;
use std::collections::VecDeque;

const SECRET: &str = "e30.assertion.secret";

/// Register an identity for `relay_url` whose assertions the test controls.
pub(crate) struct TestIdentity {
    pub(crate) identity: Arc<AgentIdentity>,
    authority: String,
}

impl TestIdentity {
    pub(crate) fn install(relay_url: &str) -> Self {
        let identity = Arc::new(AgentIdentity::new());
        let authority = colmenis_core::tenant::relay_url_authority(relay_url);
        IDENTITIES
            .write()
            .unwrap()
            .push((authority.clone(), identity.clone()));
        Self {
            identity,
            authority,
        }
    }

    pub(crate) fn issue(&self, assertion: &str, secs: u64) {
        self.identity.publish(&minted(assertion, secs)).unwrap();
    }
}

impl Drop for TestIdentity {
    fn drop(&mut self) {
        IDENTITIES
            .write()
            .unwrap()
            .retain(|(relay, _)| *relay != self.authority);
    }
}

fn minted(assertion: &str, secs: u64) -> Minted {
    Minted {
        assertion: assertion.into(),
        refresh_in: Duration::from_secs(secs / 2),
        expires_in: Duration::from_secs(secs),
    }
}

type Answer = fn() -> Result<Minted, MintError>;

/// An adapter that plays back answers, the last one forever, and a grant file.
struct Script {
    answers: Mutex<VecDeque<Answer>>,
    calls: Arc<Mutex<Vec<Instant>>>,
    grant: Arc<Mutex<String>>,
}

impl Exchange for Script {
    async fn mint(&self) -> Result<Minted, MintError> {
        self.calls.lock().unwrap().push(Instant::now());
        let mut answers = self.answers.lock().unwrap();
        let answer = answers[0];
        if answers.len() > 1 {
            answers.pop_front();
        }
        answer()
    }
    fn grant(&self) -> Option<String> {
        Some(self.grant.lock().unwrap().clone())
    }
}

fn granted() -> Result<Minted, MintError> {
    Ok(minted(SECRET, 300))
}
fn refused() -> Result<Minted, MintError> {
    Err(MintError::Refused("the owner has no access".into()))
}
fn down() -> Result<Minted, MintError> {
    Err(MintError::Unavailable {
        reason: "HTTP 502".into(),
        retry_after: None,
    })
}
fn throttled() -> Result<Minted, MintError> {
    Err(MintError::Unavailable {
        reason: "HTTP 429".into(),
        retry_after: Some(Duration::from_secs(17)),
    })
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct Kept {
    identity: Arc<AgentIdentity>,
    calls: Arc<Mutex<Vec<Instant>>>,
    grant: Arc<Mutex<String>>,
    log: Log,
    started: Instant,
    task: tokio::task::JoinHandle<()>,
    _log: tracing::subscriber::DefaultGuard,
    dir: tempfile::TempDir,
}

impl Drop for Kept {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Kept {
    fn new(answers: &[Answer]) -> Self {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || writer.clone())
            .finish();
        let _log = tracing::subscriber::set_default(subscriber);
        let dir = tempfile::tempdir().unwrap();
        let identity = Arc::new(AgentIdentity::new());
        let script = Script {
            answers: Mutex::new(answers.iter().copied().collect()),
            calls: Arc::default(),
            grant: Arc::new(Mutex::new("bbag_one".into())),
        };
        let (calls, grant) = (script.calls.clone(), script.grant.clone());
        let files = SharedFiles {
            dir: dir.path().into(),
            git_scope: "https://relay.example/git".into(),
        };
        Self {
            started: Instant::now(),
            task: tokio::spawn(keep(
                script,
                identity.clone(),
                files,
                "relay.example".into(),
            )),
            identity,
            calls,
            grant,
            log,
            _log,
            dir,
        }
    }
    /// Seconds after the start at which the adapter was asked.
    fn asked_at(&self) -> Vec<u64> {
        let calls = self.calls.lock().unwrap();
        calls
            .iter()
            .map(|at| (*at - self.started).as_secs())
            .collect()
    }
    fn logged(&self, text: &str) -> usize {
        let log = self.log.0.lock().unwrap();
        String::from_utf8_lossy(&log).matches(text).count()
    }
}

const OFFLINE: &str = "this agent is offline";

#[tokio::test(start_paused = true)]
async fn assertions_are_renewed_at_half_life_and_never_logged() {
    let kept = Kept::new(&[granted]);
    sleep(Duration::from_secs(460)).await;
    assert_eq!(kept.asked_at(), [0, 150, 300, 450]);
    assert!(kept.identity.current().is_some());
    assert_eq!(kept.logged("secret") + kept.logged("bbag_"), 0);
    assert!(kept.logged("renewed") > 0, "the log was captured");
    let evidence = kept.identity.current().unwrap();
    assert!(!format!("{:?}", evidence.header).contains("secret"));
}

#[tokio::test(start_paused = true)]
async fn an_unreachable_adapter_is_retried_with_backoff_forever() {
    let kept = Kept::new(&[throttled, down]);
    sleep(Duration::from_secs(600)).await;
    let at = kept.asked_at();
    assert_eq!(at[1], 17, "Retry-After is honored: {at:?}");
    let gaps: Vec<u64> = at[1..].windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps[0] <= 3 && gaps[2] >= 5, "{gaps:?}");
    assert!(gaps.iter().all(|g| *g <= 73), "{gaps:?}");
    assert!(gaps.len() >= 10, "{gaps:?}");
    assert_eq!(kept.logged(OFFLINE), 0);
}

#[tokio::test(start_paused = true)]
async fn a_refused_grant_is_reported_once_and_retried_slowly() {
    let kept = Kept::new(&[refused]);
    sleep(Duration::from_secs(1_000)).await;
    assert_eq!(kept.asked_at(), [0, 300, 600, 900]);
    assert_eq!(kept.logged(OFFLINE), 1);

    // A new grant in the file is tried at the next look.
    *kept.grant.lock().unwrap() = "bbag_two".into();
    sleep(Duration::from_secs(6)).await;
    assert_eq!(kept.asked_at().len(), 5);
    assert_eq!(kept.logged(OFFLINE), 1);
}

/// The server ends the old grant as it issues the next, before the new one
/// reaches the mounted file.
#[tokio::test(start_paused = true)]
async fn a_renewal_seen_late_costs_neither_the_assertion_nor_an_alarm() {
    let kept = Kept::new(&[granted, refused, granted]);
    sleep(Duration::from_secs(152)).await;
    assert_eq!(kept.asked_at(), [0, 150]);
    assert!(
        kept.identity.current().is_some(),
        "the last one still works"
    );
    sleep(Duration::from_secs(40)).await;
    *kept.grant.lock().unwrap() = "bbag_two".into();
    sleep(Duration::from_secs(6)).await;
    assert_eq!(kept.asked_at().len(), 3);
    assert_eq!(kept.logged(OFFLINE), 0);
}

#[tokio::test(start_paused = true)]
async fn losing_access_is_reported_when_the_last_assertion_runs_out() {
    let kept = Kept::new(&[granted, refused]);
    sleep(Duration::from_secs(290)).await;
    assert_eq!(kept.logged(OFFLINE), 0);
    sleep(Duration::from_secs(20)).await;
    assert!(kept.identity.current().is_none());
    assert_eq!(kept.logged(OFFLINE), 1);
    sleep(Duration::from_secs(2_000)).await;
    assert_eq!(kept.logged(OFFLINE), 1);
}

#[tokio::test(start_paused = true)]
async fn a_connection_is_replaced_only_for_a_newer_assertion() {
    let identity = AgentIdentity::new();
    identity.publish(&minted("a.b.c", 300)).unwrap();
    identity.presented(&identity.current().unwrap());
    let start = Instant::now();
    // Near the end but nothing newer: the connection stays.
    tokio::time::timeout(Duration::from_secs(280), identity.replacement_due())
        .await
        .unwrap_err();
    identity.publish(&minted("d.e.f", 300)).unwrap();
    identity.replacement_due().await;
    assert_eq!(start.elapsed().as_secs(), 280);
    // With one at hand it is due a minute before the end.
    identity.presented(&identity.current().unwrap());
    sleep(Duration::from_secs(150)).await;
    identity.publish(&minted("g.h.i", 300)).unwrap();
    identity.replacement_due().await;
    assert_eq!(start.elapsed().as_secs(), 280 + 240);
}

#[tokio::test(start_paused = true)]
async fn git_and_commands_find_the_assertion_for_this_relay_only() {
    let kept = Kept::new(&[granted]);
    sleep(Duration::from_secs(1)).await;
    let (bare, include) = (
        kept.dir.path().join("assertion"),
        kept.dir.path().join("gitconfig"),
    );
    assert_eq!(std::fs::read_to_string(&bare).unwrap(), SECRET);
    #[cfg(unix)]
    for file in [&bare, &include] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let mut env = vec![("GIT_CONFIG_COUNT".to_owned(), "1".to_owned())];
    env.push(("GIT_CONFIG_KEY_0".into(), "http.extraHeader".into()));
    env.push(("GIT_CONFIG_VALUE_0".into(), "X-Operator: 1".into()));
    crate::git::append_config(&mut env, "include.path", include.to_str().unwrap());
    let header = |url: &str| {
        let output = std::process::Command::new("git")
            .args(["config", "--get-urlmatch", "http.extraHeader", url])
            .envs(env.iter().cloned())
            .output()
            .unwrap();
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let ours = format!("{IDENTITY_HEADER}: Bearer {SECRET}");
    assert_eq!(header("https://relay.example/git/owner/repo"), ours);
    assert_eq!(header("https://relay.example/other"), "X-Operator: 1");
    assert_eq!(header("https://elsewhere.example/git/a/b"), "X-Operator: 1");
}

#[test]
fn an_identity_answers_for_its_relay_only() {
    let _installed = TestIdentity::install("wss://only-here.example");
    for same in [
        "wss://only-here.example/",
        "https://only-here.example",
        "https://Only-Here.example:443/query",
    ] {
        assert!(for_relay(same).is_some(), "{same}");
    }
    for other in [
        "https://only-here.example:8443",
        "https://a.only-here.example",
        "https://example",
    ] {
        assert!(for_relay(other).is_none(), "{other}");
    }
}

/// The environment reaches both the agent process and its MCP server, and
/// nothing is added while the feature is off.
#[tokio::test]
async fn commands_get_the_settings_only_when_an_identity_is_configured() {
    let mut config = crate::build_mcp_servers_tests::test_config();
    config.relay_url = "wss://settings.example".into();
    assert!(start(&mut config).unwrap().is_none());
    let untouched = config.persona_env_vars.clone();
    assert!(!untouched.iter().any(|(n, _)| n.contains("IDENTITY")));

    config.persona_env_vars.extend([
        (AGENT_GRANT_FILE_ENV.into(), "/run/grant".into()),
        (
            FEDERATED_IDENTITY_ADAPTER_ENV.into(),
            "https://adapter.example".into(),
        ),
    ]);
    let script = Script {
        answers: Mutex::new([granted as Answer].into()),
        calls: Arc::default(),
        grant: Arc::default(),
    };
    let guard = start_with(&mut config, script).unwrap();
    assert!(for_relay("wss://settings.example").is_some());
    let servers = crate::build_mcp_servers(&config);
    let names: Vec<_> = servers[0].env.iter().map(|e| e.name.as_str()).collect();
    for name in [
        AGENT_GRANT_FILE_ENV,
        FEDERATED_IDENTITY_ADAPTER_ENV,
        ASSERTION_FILE_ENV,
        "GIT_CONFIG_COUNT",
    ] {
        assert_eq!(names.iter().filter(|n| **n == name).count(), 1, "{name}");
    }
    let shared = config.persona_env_vars.last().unwrap().1.clone();
    for_relay("wss://settings.example").unwrap().ready().await;
    drop(guard);
    assert!(for_relay("wss://settings.example").is_none());
    assert!(!Path::new(&shared).exists());
}
