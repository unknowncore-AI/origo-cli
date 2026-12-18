use crate::{McpError, Result};
use ipnet::IpNet;
use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    Client, ClientBuilder, Url,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    path::Path,
    process::Command,
    sync::Arc,
};

pub type ProcessPreparer =
    Arc<dyn Fn(&[String], &Path, &BTreeMap<String, String>) -> Result<aros_execution::PreparedStdio> + Send + Sync>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConnectionPolicy {
    pub ambient_credentials: bool,
    pub allowed_environment: BTreeSet<String>,
    pub http: Option<HttpEgressPolicy>,
}

impl Default for ConnectionPolicy {
    fn default() -> Self {
        Self {
            ambient_credentials: true,
            allowed_environment: BTreeSet::new(),
            http: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpEgressPolicy {
    pub allow_public: bool,
    pub allowed_origins: BTreeSet<String>,
    pub private_networks: Vec<IpNet>,
    pub denied_networks: Vec<IpNet>,
}

impl Default for HttpEgressPolicy {
    fn default() -> Self {
        Self {
            allow_public: true,
            allowed_origins: BTreeSet::new(),
            private_networks: Vec::new(),
            denied_networks: Vec::new(),
        }
    }
}

impl ConnectionPolicy {
    pub fn denied_destination(error: &reqwest::Error) -> bool {
        let mut source: &(dyn std::error::Error + 'static) = error;
        loop {
            if source.is::<UnassignedDestination>() {
                return true;
            }
            match source.source() {
                Some(next) => source = next,
                None => return false,
            }
        }
    }

    pub(crate) fn request_error(error: reqwest::Error) -> McpError {
        if Self::denied_destination(&error) {
            invalid("This network destination is not assigned to the research workspace")
        } else {
            McpError::Transport("HTTP request disconnected; outcome is not known".into())
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self
            .allowed_environment
            .iter()
            .any(|name| name.is_empty() || name.contains(['=', '\0']))
        {
            return Err(invalid(
                "allowed_environment requires environment variable names",
            ));
        }
        if let Some(http) = &self.http {
            for origin in &http.allowed_origins {
                let url = http_url(origin)?;
                if url.path() != "/" || url.query().is_some() || url.fragment().is_some() {
                    return Err(invalid("allowed_origins requires HTTP(S) origins without paths, queries or fragments"));
                }
            }
        }
        Ok(())
    }

    pub fn environment_credential(&self, name: &str) -> Result<String> {
        if !self.ambient_credentials && !self.allowed_environment.contains(name) {
            return Err(invalid("This deployment has not assigned the requested environment credential; select a saved connection or ask its operator to bind the credential"));
        }
        std::env::var(name)
            .map_err(|_| invalid("The assigned environment credential is unavailable"))
    }

    pub fn require_ambient_credentials(&self) -> Result<()> {
        if self.ambient_credentials {
            Ok(())
        } else {
            Err(invalid("This deployment has not assigned an AWS credential chain; select a bound connection or credential helper instead of the Host's ambient IAM identity"))
        }
    }

    pub fn helper_environment(&self) -> BTreeMap<String, String> {
        if self.ambient_credentials {
            std::env::vars_os()
                .filter_map(|(key, value)| {
                    Some((key.into_string().ok()?, value.into_string().ok()?))
                })
                .collect()
        } else {
            self.process_environment()
                .into_iter()
                .chain(
                    self.allowed_environment.iter().filter_map(|name| {
                        std::env::var(name).ok().map(|value| (name.clone(), value))
                    }),
                )
                .collect()
        }
    }

    pub(crate) fn process_environment(&self) -> BTreeMap<String, String> {
        let mut environment = process_environment();
        if !self.ambient_credentials {
            for name in ["HOME", "USERPROFILE", "TEMP", "TMP", "TMPDIR"] {
                environment.remove(name);
            }
        }
        environment
    }

    pub fn http_client(&self, builder: ClientBuilder) -> Result<Client> {
        self.validate()?;
        let builder = builder.redirect(reqwest::redirect::Policy::none());
        let builder = match &self.http {
            Some(policy) => builder
                .no_proxy()
                .dns_resolver(Arc::new(PolicyResolver(policy.clone()))),
            None => builder,
        };
        builder
            .build()
            .map_err(|_| invalid("HTTP client could not be configured"))
    }

    pub fn check_url(&self, url: &Url) -> Result<()> {
        if !matches!(url.scheme(), "http" | "https")
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(invalid(
                "HTTP connections require HTTP(S) without inline credentials",
            ));
        }
        let Some(policy) = &self.http else {
            return Ok(());
        };
        let declared = policy.declares_origin(url);
        if !policy.allow_public && !declared {
            return Err(invalid(
                "This HTTP origin is not assigned to the research workspace",
            ));
        }
        let ip = url
            .host_str()
            .and_then(|host| host.trim_matches(['[', ']']).parse::<IpAddr>().ok());
        if let Some(ip) = ip {
            if !policy.allows_address(ip, declared) {
                return Err(invalid("This network address is outside the deployment's permitted destinations; configure the intended LAN service explicitly"));
            }
        }
        Ok(())
    }

    pub(crate) async fn send(
        &self,
        client: &Client,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response> {
        let request = request
            .build()
            .map_err(|_| invalid("HTTP request could not be constructed"))?;
        self.check_url(request.url())?;
        client.execute(request).await.map_err(Self::request_error)
    }
}

impl HttpEgressPolicy {
    fn declares_origin(&self, url: &Url) -> bool {
        self.allowed_origins
            .iter()
            .any(|origin| Url::parse(origin).is_ok_and(|allowed| allowed.origin() == url.origin()))
    }

    fn declares_host(&self, host: &str) -> bool {
        self.allowed_origins.iter().any(|origin| {
            Url::parse(origin).is_ok_and(|allowed| {
                allowed
                    .host_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(host))
            })
        })
    }

    fn allows_address(&self, address: IpAddr, declared: bool) -> bool {
        let address = canonical_ip(address);
        if self.denied_networks.iter().any(|network| network.contains(&address)) {
            return false;
        }
        self.private_networks
            .iter()
            .any(|network| network.contains(&address))
            || ((self.allow_public || declared) && public_address(address))
    }
}

struct PolicyResolver(HttpEgressPolicy);

#[derive(Debug, thiserror::Error)]
#[error("network destination is not assigned to the research workspace")]
struct UnassignedDestination;

impl Resolve for PolicyResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        let policy = self.0.clone();
        Box::pin(async move {
            let declared = policy.declares_host(&host);
            if !policy.allow_public && !declared {
                return Err(UnassignedDestination.into());
            }
            let addresses = tokio::net::lookup_host((host.as_str(), 0))
                .await?
                .filter(|address| policy.allows_address(address.ip(), declared))
                .collect::<Vec<_>>();
            if addresses.is_empty() {
                return Err(UnassignedDestination.into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(ip) => ip
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(ip)),
        ip => ip,
    }
}

fn public_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_multicast()
                && !ip.is_documentation()
                && !ip.is_broadcast()
                && a != 0
                && a < 240
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && (18..=19).contains(&b))
                && !(a == 192 && b == 0 && c == 0)
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            segments[0] & 0xe000 == 0x2000
                && !(segments[0] == 0x2001 && segments[1] < 0x200)
                && !(segments[0] == 0x2001 && segments[1] == 0xdb8)
                && segments[0] != 0x2002
        }
    }
}

fn http_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| invalid("HTTP origin is invalid"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid(
            "HTTP origins require HTTP(S) without inline credentials",
        ));
    }
    Ok(url)
}

pub(crate) fn process_environment() -> BTreeMap<String, String> {
    [
        "PATH",
        "HOME",
        "USERPROFILE",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "TEMP",
        "TMP",
        "TMPDIR",
        "LANG",
        "LC_ALL",
    ]
    .into_iter()
    .filter_map(|name| std::env::var(name).ok().map(|value| (name.into(), value)))
    .collect()
}

pub fn personal_process_preparer() -> ProcessPreparer {
    Arc::new(|argv, cwd, env| {
        let program = argv
            .first()
            .ok_or_else(|| invalid("A process command is required"))?;
        let mut command = Command::new(program);
        command
            .args(&argv[1..])
            .current_dir(cwd)
            .env_clear()
            .envs(env);
        Ok(aros_execution::PreparedStdio::direct(command))
    })
}

fn invalid(message: &str) -> McpError {
    McpError::Configuration(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    fn restricted() -> ConnectionPolicy {
        ConnectionPolicy {
            ambient_credentials: false,
            http: Some(HttpEgressPolicy::default()),
            ..Default::default()
        }
    }

    #[test]
    fn explicit_network_grants_preserve_lan_and_cover_ip_literals() {
        let mut policy = restricted();
        for address in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "100.64.0.1",
            "[::1]",
            "[::ffff:127.0.0.1]",
            "[fd00::1]",
        ] {
            assert!(
                policy
                    .check_url(&Url::parse(&format!("http://{address}:8105")).unwrap())
                    .is_err(),
                "{address}"
            );
        }
        policy
            .check_url(&Url::parse("https://8.8.8.8").unwrap())
            .unwrap();
        policy
            .http
            .as_mut()
            .unwrap()
            .private_networks
            .push("10.42.0.0/16".parse().unwrap());
        policy
            .check_url(&Url::parse("http://10.42.1.7:8000/model").unwrap())
            .unwrap();
        assert!(policy
            .check_url(&Url::parse("http://10.43.1.7:8000/model").unwrap())
            .is_err());
        let http = policy.http.as_mut().unwrap();
        http.allow_public = false;
        http.allowed_origins.insert("http://10.42.1.7:8000".into());
        policy
            .check_url(&Url::parse("http://10.42.1.7:8000/model").unwrap())
            .unwrap();
        assert!(policy
            .check_url(&Url::parse("http://10.42.1.7:9000/model").unwrap())
            .is_err());
        assert!(policy
            .check_url(&Url::parse("https://8.8.8.8").unwrap())
            .is_err());
        ConnectionPolicy::default()
            .check_url(&Url::parse("http://127.0.0.1:8105").unwrap())
            .unwrap();
    }

    #[tokio::test]
    async fn resolved_localhost_is_blocked_then_declared_access_works_without_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://localhost:{}/model", address.port());
        let mut policy = restricted();
        let client = policy.http_client(Client::builder()).unwrap();
        let error = policy.send(&client, client.get(&url)).await.unwrap_err();
        assert!(matches!(error, McpError::Configuration(_)), "{error}");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(40), listener.accept())
                .await
                .is_err()
        );

        policy
            .http
            .as_mut()
            .unwrap()
            .private_networks
            .push("127.0.0.1/32".parse().unwrap());
        let http = policy.http.as_mut().unwrap();
        http.allowed_origins.insert(format!("http://localhost:{}", address.port()));
        http.denied_networks = vec![
            "127.0.0.1/32".parse().unwrap(),
            "::1/128".parse().unwrap(),
            "8.8.8.8/32".parse().unwrap(),
        ];
        for literal in ["127.0.0.1", "[::ffff:127.0.0.1]", "[::1]", "8.8.8.8"] {
            assert!(policy.check_url(&Url::parse(&format!("http://{literal}")).unwrap()).is_err());
        }
        let client = policy.http_client(Client::builder()).unwrap();
        assert!(matches!(policy.send(&client, client.get(&url)).await, Err(McpError::Configuration(_))));
        assert!(tokio::time::timeout(std::time::Duration::from_millis(40), listener.accept()).await.is_err());
        policy.http.as_mut().unwrap().denied_networks.clear();
        let client = policy.http_client(Client::builder()).unwrap();
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = [0; 1024];
            let n = socket.read(&mut bytes).await.unwrap();
            assert!(String::from_utf8_lossy(&bytes[..n]).starts_with("GET /model "));
            socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/credentials\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
        });
        let response = policy.send(&client, client.get(&url)).await.unwrap();
        assert_eq!(response.status().as_u16(), 302);
        peer.await.unwrap();
    }

    #[test]
    fn environment_credentials_require_assignment_without_disclosing_values() {
        let key = format!("ORIGO_POLICY_{}", uuid::Uuid::new_v4().simple());
        std::env::set_var(&key, "synthetic-private-token");
        let mut policy = restricted();
        let error = policy.environment_credential(&key).unwrap_err().to_string();
        assert!(!error.contains("synthetic-private-token"));
        assert!(!policy.helper_environment().contains_key(&key));
        assert!(policy.require_ambient_credentials().is_err());
        policy.allowed_environment.insert(key.clone());
        assert_eq!(
            policy.environment_credential(&key).unwrap(),
            "synthetic-private-token"
        );
        assert_eq!(policy.helper_environment()[&key], "synthetic-private-token");
        assert_eq!(
            ConnectionPolicy::default()
                .environment_credential(&key)
                .unwrap(),
            "synthetic-private-token"
        );
        std::env::remove_var(key);
    }
}
