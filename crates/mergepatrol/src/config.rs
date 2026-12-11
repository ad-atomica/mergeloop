use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use mergepatrol_billing::StripeConfig;
use mergepatrol_core::{AgentSettings, DEFAULT_LABEL, Provider, RepoSettings};

/// Settings from the environment. Everything else is set up in the dashboard, or in each repo's
/// config file.
pub struct Config {
    /// Encrypts the secrets stored in the database: the GitHub App and the Anthropic API key.
    /// The current key, then any it replaces.
    pub secret_key: String,
    pub database_url: String,
    /// The hosted GitHub App. Without it, the App is created in the dashboard (self-hosting).
    pub hosted_app: Option<HostedApp>,
    /// Where users reach the dashboard. GitHub redirects back here during setup and sign-in.
    pub public_url: String,
    /// The GitHub organization whose members alone can use MergeLoop. `None`: any GitHub user.
    pub allowed_org: Option<String>,
    /// The settings of a repo whose config file leaves them out.
    pub repo_defaults: RepoSettings,
    pub data_dir: PathBuf,
    pub poll: Duration,
    pub bind: SocketAddr,
    pub max_jobs: usize,
    /// Gets a PR ready off the lane, before its review. Off, as with
    /// `MERGEPATROL_PREP=false`, a PR's rebase, checks and fixes all run in the lane.
    pub prep: bool,
    pub executor: ExecutorConfig,
    /// Where jobs reach the orchestrator: its model API proxy, and a remote job's link.
    /// `public_url` by default, without `job_proxy_bind`.
    pub job_proxy_url: String,
    /// A second listener that serves only what jobs use, which `bind` then does not: for jobs that
    /// cannot reach `bind`, as the Docker sandbox network reaches the host on one port only, and
    /// to keep it off a public dashboard.
    pub job_proxy_bind: Option<SocketAddr>,
    /// Another Responses API in place of OpenAI's, such as a LiteLLM proxy: the root, without
    /// `/v1`. The proxy sends the agents' OpenAI API requests there, with the workspace's OpenAI
    /// key, which the dashboard checks there. A ChatGPT login still goes to ChatGPT.
    pub openai_upstream: Option<String>,
    /// The PostHog project key. Product analytics are off without it, as when self-hosted.
    pub posthog_key: Option<String>,
    pub posthog_host: String,
    /// Billing, hosted. Off without it, as when self-hosted: no plan limits.
    pub stripe: Option<StripeConfig>,
}

/// Where rebase jobs run.
pub enum ExecutorConfig {
    /// A subprocess on this machine. No isolation: for development.
    Local,
    /// A container per job. Production uses the gVisor runtime (`runsc`).
    Docker {
        image: String,
        runtime: Option<String>,
        network: Option<String>,
        resolv_conf: Option<String>,
        memory: String,
        cpus: String,
    },
    /// A GKE sandbox per job, claimed from an Agent Sandbox warm pool, which reaches back to
    /// `job_proxy_url`. The orchestrator runs in the same cluster.
    AgentSandbox {
        namespace: String,
        warm_pool: String,
    },
    /// A Kelos Task per rebase or fix job, which a TaskSpawner in `namespace` creates when the
    /// orchestrator posts the job to its source of the generic webhook at `webhook_url`. The
    /// Task reaches back to `job_proxy_url`. No review: the spawners hold the agents.
    Kelos {
        namespace: String,
        webhook_url: String,
        rebase_source: String,
        fix_source: String,
    },
}

pub struct HostedApp {
    pub id: u64,
    pub private_key: String,
    pub client_id: String,
    pub client_secret: String,
    /// Off without it: the queue only polls.
    pub webhook_secret: Option<String>,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let secret_key = secret_key()?;
        let provider = match var("MERGEPATROL_PROVIDER") {
            Some(p) => Provider::parse(&p).with_context(|| {
                format!("MERGEPATROL_PROVIDER: {p:?} is not anthropic or openai")
            })?,
            None => Provider::Anthropic,
        };
        let model = match (provider, var("MERGEPATROL_MODEL")) {
            (_, Some(model)) => model,
            (Provider::Anthropic, None) => "claude-opus-5-5".into(),
            (_, None) => bail!(
                "MERGEPATROL_MODEL: set the {} model to use",
                provider.name()
            ),
        };
        let repo_defaults = RepoSettings {
            label: opt("MERGEPATROL_LABEL", DEFAULT_LABEL),
            batch_size: opt("MERGEPATROL_BATCH_SIZE", "8").parse()?,
            agent: AgentSettings {
                provider,
                model,
                effort: opt("MERGEPATROL_EFFORT", "medium"),
                overrides: Default::default(),
            },
            verify: Vec::new(),
            fix_ci: Default::default(),
            branches: Vec::new(),
            review: Default::default(),
        };
        repo_defaults.check().map_err(|e| {
            anyhow::anyhow!("MERGEPATROL_LABEL, _BATCH_SIZE, _PROVIDER, _MODEL or _EFFORT: {e}")
        })?;
        let public_url = opt("MERGEPATROL_PUBLIC_URL", "http://localhost:8080");
        Ok(Self {
            secret_key,
            database_url: req("MERGEPATROL_DATABASE_URL")?,
            hosted_app: hosted_app()?,
            job_proxy_url: job_proxy_url(
                var("MERGEPATROL_JOB_PROXY_URL"),
                var("MERGEPATROL_JOB_PROXY_BIND").is_some(),
                &public_url,
            )?,
            job_proxy_bind: var("MERGEPATROL_JOB_PROXY_BIND")
                .map(|b| b.parse())
                .transpose()
                .context("MERGEPATROL_JOB_PROXY_BIND")?,
            openai_upstream: openai_upstream(var("MERGEPATROL_OPENAI_UPSTREAM"))
                .context("MERGEPATROL_OPENAI_UPSTREAM")?,
            public_url,
            allowed_org: allowed_org(var("MERGEPATROL_ALLOWED_ORG"))
                .context("MERGEPATROL_ALLOWED_ORG")?,
            repo_defaults,
            data_dir: opt("MERGEPATROL_DATA_DIR", "./data").into(),
            poll: Duration::from_secs(opt("MERGEPATROL_POLL_SECS", "60").parse()?),
            bind: opt("MERGEPATROL_BIND", "127.0.0.1:8080").parse()?,
            max_jobs: opt("MERGEPATROL_MAX_JOBS", "4").parse()?,
            prep: opt("MERGEPATROL_PREP", "true").parse()?,
            executor: match opt("MERGEPATROL_EXECUTOR", "local").as_str() {
                "local" => ExecutorConfig::Local,
                "docker" => ExecutorConfig::Docker {
                    image: opt("MERGEPATROL_JOB_IMAGE", "mergepatrol-job:latest"),
                    runtime: var("MERGEPATROL_JOB_RUNTIME"),
                    network: var("MERGEPATROL_JOB_NETWORK"),
                    resolv_conf: var("MERGEPATROL_JOB_RESOLV_CONF"),
                    memory: opt("MERGEPATROL_JOB_MEMORY", "4g"),
                    cpus: opt("MERGEPATROL_JOB_CPUS", "2"),
                },
                "agent-sandbox" => ExecutorConfig::AgentSandbox {
                    namespace: opt("MERGEPATROL_SANDBOX_NAMESPACE", "mergepatrol-jobs"),
                    warm_pool: opt("MERGEPATROL_SANDBOX_WARM_POOL", "mergepatrol-job"),
                },
                "kelos" => kelos(var)?,
                other => {
                    bail!(
                        "MERGEPATROL_EXECUTOR: {other:?} is not local, docker, agent-sandbox or kelos"
                    )
                }
            },
            posthog_key: var("MERGEPATROL_POSTHOG_KEY"),
            posthog_host: opt("MERGEPATROL_POSTHOG_HOST", "https://us.i.posthog.com"),
            stripe: stripe()?,
        })
    }
}

/// All four variables, or none.
fn hosted_app() -> Result<Option<HostedApp>> {
    let names = [
        "MERGEPATROL_GITHUB_APP_ID",
        "MERGEPATROL_GITHUB_APP_PRIVATE_KEY",
        "MERGEPATROL_GITHUB_CLIENT_ID",
        "MERGEPATROL_GITHUB_CLIENT_SECRET",
    ];
    let values: Vec<Option<String>> = names.iter().map(|n| var(n)).collect();
    match values.as_slice() {
        [None, None, None, None] => Ok(None),
        [Some(id), Some(key), Some(client_id), Some(secret)] => Ok(Some(HostedApp {
            id: id.parse().context("MERGEPATROL_GITHUB_APP_ID")?,
            private_key: key.clone(),
            client_id: client_id.clone(),
            client_secret: secret.clone(),
            webhook_secret: var("MERGEPATROL_GITHUB_WEBHOOK_SECRET"),
        })),
        _ => bail!(
            "set all of {} for the hosted GitHub App, or none",
            names.join(", ")
        ),
    }
}

/// The three variables, or none.
fn stripe() -> Result<Option<StripeConfig>> {
    let names = [
        "MERGEPATROL_STRIPE_SECRET_KEY",
        "MERGEPATROL_STRIPE_WEBHOOK_SECRET",
        "MERGEPATROL_STRIPE_PRICE",
    ];
    let values: Vec<Option<String>> = names.iter().map(|n| var(n)).collect();
    match values.as_slice() {
        [None, None, None] => Ok(None),
        [Some(secret_key), Some(webhook_secret), Some(price)] => Ok(Some(StripeConfig {
            secret_key: secret_key.clone(),
            webhook_secret: webhook_secret.clone(),
            price: price.clone(),
        })),
        _ => bail!("set all of {} for billing, or none", names.join(", ")),
    }
}

/// From `MERGEPATROL_SECRET_KEY`, or the file at `MERGEPATROL_SECRET_KEY_FILE`.
fn secret_key() -> Result<String> {
    let key = match (
        var("MERGEPATROL_SECRET_KEY"),
        var("MERGEPATROL_SECRET_KEY_FILE"),
    ) {
        (Some(_), Some(_)) => {
            bail!("set MERGEPATROL_SECRET_KEY or MERGEPATROL_SECRET_KEY_FILE, not both")
        }
        (Some(key), None) => key,
        (None, Some(path)) => std::fs::read_to_string(&path)
            .with_context(|| format!("MERGEPATROL_SECRET_KEY_FILE: read {path}"))?,
        (None, None) => String::new(),
    };
    let key = key.trim();
    if key.is_empty() {
        bail!(
            "MERGEPATROL_SECRET_KEY is not set: generate one with `openssl rand -base64 32`, and keep it: it decrypts the stored secrets"
        );
    }
    Ok(key.to_owned())
}

/// An http or https root, without `/v1`: the proxy adds `/v1/responses`.
fn openai_upstream(value: Option<String>) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let url = http_root(&value)?;
    let path = url.path().trim_end_matches('/').to_ascii_lowercase();
    if path.ends_with("/v1") || path.ends_with("/v1/responses") {
        bail!("{url} ends in /v1 or /v1/responses: give the root, as the proxy adds /v1/responses");
    }
    Ok(Some(url.as_str().trim_end_matches('/').to_owned()))
}

/// An http or https URL of only a scheme, host, port and path. The value is not repeated in the
/// errors: it may hold a password.
fn http_root(value: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(value.trim()).context("not a URL")?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("give the scheme, host, port and path only");
    }
    if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
        bail!("not an http or https URL");
    }
    Ok(url)
}

/// `MERGEPATROL_EXECUTOR=kelos`'s settings, from `var`.
fn kelos(var: impl Fn(&str) -> Option<String>) -> Result<ExecutorConfig> {
    const NAMESPACE: &str = "MERGEPATROL_KELOS_NAMESPACE";
    const WEBHOOK: &str = "MERGEPATROL_KELOS_WEBHOOK_URL";
    let namespace = var(NAMESPACE).with_context(|| {
        format!("{NAMESPACE} is not set: the namespace of the TaskSpawners and their Tasks")
    })?;
    // A namespace, and a source as Kelos accepts one: a DNS label.
    let is_name = |s: &str| {
        !s.is_empty()
            && s.len() <= 63
            && s.bytes()
                .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
            && !s.starts_with('-')
            && !s.ends_with('-')
    };
    if !is_name(&namespace) {
        bail!("{NAMESPACE}: not a namespace name");
    }
    let webhook = var(WEBHOOK).with_context(|| {
        format!("{WEBHOOK} is not set: the root of Kelos's generic webhook server")
    })?;
    let webhook_url = http_root(&webhook).context(WEBHOOK)?;
    if webhook_url
        .path()
        .trim_end_matches('/')
        .ends_with("/webhook")
    {
        bail!("{WEBHOOK}: give the root, without /webhook: MergeLoop adds /webhook/<source>");
    }
    let source = |name: &str, default: &str| {
        let source = var(name).unwrap_or_else(|| default.to_owned());
        if !is_name(&source) {
            bail!("{name}: give a TaskSpawner's source: lowercase letters, digits and -");
        }
        Ok(source)
    };
    Ok(ExecutorConfig::Kelos {
        namespace,
        webhook_url: webhook_url.as_str().trim_end_matches('/').to_owned(),
        rebase_source: source("MERGEPATROL_KELOS_SOURCE_REBASE", "mergeloop-rebase")?,
        fix_source: source("MERGEPATROL_KELOS_SOURCE_FIX", "mergeloop-fix")?,
    })
}

/// Where jobs reach the orchestrator. The dashboard's address is wrong with a listener of their
/// own, which only `MERGEPATROL_JOB_PROXY_URL` can give.
fn job_proxy_url(url: Option<String>, own_listener: bool, public_url: &str) -> Result<String> {
    match url {
        Some(url) => Ok(url),
        None if own_listener => {
            bail!("MERGEPATROL_JOB_PROXY_BIND needs MERGEPATROL_JOB_PROXY_URL")
        }
        None => Ok(public_url.to_owned()),
    }
}

/// A GitHub organization's name. It goes in the paths of GitHub's API.
fn allowed_org(value: Option<String>) -> Result<Option<String>> {
    let Some(org) = value else {
        return Ok(None);
    };
    let org = org.trim();
    if org.is_empty() || !org.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("{org:?} is not the name of a GitHub organization");
    }
    Ok(Some(org.to_owned()))
}

/// Empty is unset: compose's `${X:-}` passes an empty variable.
fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

fn req(name: &str) -> Result<String> {
    var(name).with_context(|| format!("{name} is not set"))
}

fn opt(name: &str, default: &str) -> String {
    var(name).unwrap_or_else(|| default.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jobs_use_the_dashboards_address_unless_they_have_a_listener() {
        let url =
            |u: Option<&str>, own| job_proxy_url(u.map(Into::into), own, "https://m.dev").ok();
        assert_eq!(url(None, false).as_deref(), Some("https://m.dev"));
        assert_eq!(url(None, true), None);
        assert_eq!(url(Some("http://j:1"), true).as_deref(), Some("http://j:1"));
    }

    #[test]
    fn the_allowed_org_is_one_name() {
        let parse = |v: &str| allowed_org(Some(v.into()));
        assert_eq!(allowed_org(None).unwrap(), None);
        assert_eq!(parse(" ad-acme ").unwrap().as_deref(), Some("ad-acme"));
        // A value that names no organization stops the start. An empty one never gets here: `var`
        // takes it as unset, so it lets everyone in.
        for bad in [" ", "acme,other", "acme/..", "https://github.com/acme"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_openai_upstream_is_a_root_without_v1() {
        let parse = |v: &str| openai_upstream(Some(v.into()));
        assert_eq!(openai_upstream(None).unwrap(), None);
        assert_eq!(
            parse("http://litellm.litellm:4000/").unwrap().as_deref(),
            Some("http://litellm.litellm:4000")
        );
        assert_eq!(
            parse(" https://gateway.example/v1/acct/openai ")
                .unwrap()
                .as_deref(),
            Some("https://gateway.example/v1/acct/openai")
        );
        let secret = parse("http://user:hunter2@litellm:4000").unwrap_err();
        assert!(!format!("{secret:#}").contains("hunter2"));
        for bad in [
            "http://litellm:4000/v1",
            "http://litellm:4000/V1/",
            "http://litellm:4000/v1/responses/",
            "http://litellm:4000?x=1",
            "http://user:pass@litellm:4000",
            "litellm:4000",
            "/",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    fn kelos_from(vars: &[(&str, &str)]) -> Result<ExecutorConfig> {
        let vars: std::collections::HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        kelos(|name| vars.get(name).cloned().filter(|v| !v.is_empty()))
    }

    #[test]
    fn the_kelos_settings_are_checked_at_startup() {
        const NS: (&str, &str) = ("MERGEPATROL_KELOS_NAMESPACE", "kelos-agents");
        const URL: &str = "MERGEPATROL_KELOS_WEBHOOK_URL";
        let ok = kelos_from(&[NS, (URL, "http://kelos-webhook-generic.kelos-system:8443/")]);
        let Ok(ExecutorConfig::Kelos {
            namespace,
            webhook_url,
            rebase_source,
            fix_source,
        }) = ok
        else {
            panic!("not kelos");
        };
        assert_eq!(namespace, "kelos-agents");
        assert_eq!(
            webhook_url,
            "http://kelos-webhook-generic.kelos-system:8443"
        );
        assert_eq!(rebase_source, "mergeloop-rebase");
        assert_eq!(fix_source, "mergeloop-fix");
        let Ok(ExecutorConfig::Kelos {
            rebase_source,
            fix_source,
            ..
        }) = kelos_from(&[
            NS,
            (URL, "http://kelos:8443"),
            ("MERGEPATROL_KELOS_SOURCE_REBASE", "atomica-rebase"),
            ("MERGEPATROL_KELOS_SOURCE_FIX", "atomica-fix-2"),
        ])
        else {
            panic!("not kelos");
        };
        assert_eq!(
            (rebase_source.as_str(), fix_source.as_str()),
            ("atomica-rebase", "atomica-fix-2")
        );

        let err = |vars: &[(&str, &str)]| format!("{:#}", kelos_from(vars).err().unwrap());
        assert!(
            err(&[(URL, "http://kelos:8443")]).contains("MERGEPATROL_KELOS_NAMESPACE is not set")
        );
        assert!(err(&[NS]).contains("MERGEPATROL_KELOS_WEBHOOK_URL is not set"));
        assert!(
            err(&[
                ("MERGEPATROL_KELOS_NAMESPACE", "Kelos"),
                (URL, "http://kelos:8443")
            ])
            .contains("not a namespace")
        );
        let secret = err(&[NS, (URL, "http://user:hunter2@kelos:8443")]);
        assert!(secret.contains("MERGEPATROL_KELOS_WEBHOOK_URL"), "{secret}");
        assert!(!secret.contains("hunter2"), "{secret}");
        for bad in [
            "http://kelos:8443/webhook",
            "http://kelos:8443?token=hunter2",
            "kelos:8443",
        ] {
            let e = err(&[NS, (URL, bad)]);
            assert!(!e.contains("hunter2"), "{e}");
        }
        for bad in [
            "a/b",
            "..",
            "a b",
            "%2F",
            "Atomica-Fix",
            "atomica_fix.v2",
            "-a",
        ] {
            let e = err(&[
                NS,
                (URL, "http://kelos:8443"),
                ("MERGEPATROL_KELOS_SOURCE_FIX", bad),
            ]);
            assert!(e.contains("MERGEPATROL_KELOS_SOURCE_FIX"), "{bad}: {e}");
        }
    }
}
