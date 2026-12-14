use std::ops::Range;
use std::sync::Arc;

use anyhow::{Context as _, bail, ensure};
use futures_util::future::{BoxFuture, Shared};
use spin_expressions::SyncResolver;
use url::Host;

/// The domain used for service chaining.
pub const SERVICE_CHAINING_DOMAIN: &str = "spin.internal";
/// The domain suffix used for service chaining.
pub const SERVICE_CHAINING_DOMAIN_SUFFIX: &str = ".spin.internal";

/// An easily cloneable, shared, boxed future of result
pub type SharedFutureResult<T> = Shared<BoxFuture<'static, Result<Arc<T>, Arc<anyhow::Error>>>>;

/// A check for whether a URL is allowed by the outbound networking configuration.
#[derive(Clone)]
pub struct OutboundAllowedHosts {
    allowed_hosts_future: SharedFutureResult<AllowedHostsConfig>,
    disallowed_host_handler: Option<Arc<dyn DisallowedHostHandler>>,
    is_empty: bool, // saves needing to resolve the future to do the "network needed" check
}

impl OutboundAllowedHosts {
    /// Creates a new `OutboundAllowedHosts` instance.
    pub fn new(
        allowed_hosts_future: SharedFutureResult<AllowedHostsConfig>,
        disallowed_host_handler: Option<Arc<dyn DisallowedHostHandler>>,
        is_empty: bool,
    ) -> Self {
        Self {
            allowed_hosts_future,
            disallowed_host_handler,
            is_empty,
        }
    }

    /// Checks address against allowed hosts
    ///
    /// Calls the [`DisallowedHostHandler`] if set and URL is disallowed.
    /// If `url` cannot be parsed, `{scheme}://` is prepended to `url` and retried.
    pub async fn check_url(&self, url: &str, scheme: &str) -> anyhow::Result<bool> {
        tracing::debug!("Checking outbound networking request to '{url}'");
        let url = match OutboundUrl::parse(url, scheme) {
            Ok(url) => url,
            Err(err) => {
                tracing::warn!(%err,
                    "A component tried to make a request to a url that could not be parsed: {url}",
                );
                return Ok(false);
            }
        };

        let allowed_hosts = self.resolve().await?;
        let is_allowed = allowed_hosts.allows(&url);
        if !is_allowed {
            tracing::debug!("Disallowed outbound networking request to '{url}'");
            self.report_disallowed_host(url.scheme(), &url.authority());
        }
        Ok(is_allowed)
    }

    /// Checks if allowed hosts permit relative requests
    ///
    /// Calls the [`DisallowedHostHandler`] if set and relative requests are
    /// disallowed.
    pub async fn check_relative_url(&self, schemes: &[&str]) -> anyhow::Result<bool> {
        tracing::debug!("Checking relative outbound networking request with schemes {schemes:?}");
        let allowed_hosts = self.resolve().await?;
        let is_allowed = allowed_hosts.allows_relative_url(schemes);
        if !is_allowed {
            tracing::debug!(
                "Disallowed relative outbound networking request with schemes {schemes:?}"
            );
            let scheme = schemes.first().unwrap_or(&"");
            self.report_disallowed_host(scheme, "self");
        }
        Ok(is_allowed)
    }

    async fn resolve(&self) -> anyhow::Result<Arc<AllowedHostsConfig>> {
        self.allowed_hosts_future
            .clone()
            .await
            .map_err(anyhow::Error::msg)
    }

    fn report_disallowed_host(&self, scheme: &str, authority: &str) {
        if let Some(handler) = &self.disallowed_host_handler {
            handler.handle_disallowed_host(scheme, authority);
        }
    }

    /// Whether the allowed hosts collection is empty.
    /// This enables "is the network needed" checks to run synchronously,
    /// without having to resolve the future.
    pub fn is_empty(&self) -> bool {
        self.is_empty
    }
}

/// A trait for handling disallowed hosts
pub trait DisallowedHostHandler: Send + Sync {
    /// Called when a host is disallowed
    fn handle_disallowed_host(&self, scheme: &str, authority: &str);
}

impl<F: Fn(&str, &str) + Send + Sync> DisallowedHostHandler for F {
    fn handle_disallowed_host(&self, scheme: &str, authority: &str) {
        self(scheme, authority);
    }
}

/// Represents a single `allowed_outbound_hosts` item.
#[derive(Eq, Debug, Clone)]
pub struct AllowedHostConfig {
    original: String,
    scheme: SchemeConfig,
    host: HostConfig,
    port: PortConfig,
}

impl AllowedHostConfig {
    /// Parses the given string as an `allowed_hosts_config` item.
    pub fn parse(url: impl Into<String>) -> anyhow::Result<Self> {
        let original = url.into();
        let url = original.trim();
        let Some((scheme, rest)) = url.split_once("://") else {
            match url {
                "*" | ":" | "" | "?" => bail!(
                    "{url:?} is not an allowed outbound host format.\nHosts must be in the form <scheme>://<host>[:<port>], with '*' wildcards allowed for each.\nIf you intended to allow all outbound networking, you can use '*://*:*' - this will obviate all network sandboxing.\nLearn more: https://spinframework.dev/v3/http-outbound#granting-http-permissions-to-components"
                ),
                _ => bail!(
                    "{url:?} does not contain a scheme (e.g., 'http://' or '*://')\nLearn more: https://spinframework.dev/v3/http-outbound#granting-http-permissions-to-components"
                ),
            }
        };
        let (host, port) = match rest.rsplit_once(':') {
            None => (rest, ""),
            Some((h, "")) => (h, ""),
            Some((h, tail)) => {
                if HostConfig::parse(rest).is_ok() {
                    (rest, "")
                } else {
                    let port = match tail.split_once('/') {
                        Some((port, path)) => {
                            if !path.is_empty() {
                                bail!("{url:?} has a path but is not allowed to");
                            }
                            port
                        }
                        None => tail,
                    };
                    (h, port)
                }
            }
        };

        let port = PortConfig::parse(port, scheme)
            .with_context(|| format!("Invalid allowed host port {port:?}"))?;
        let scheme = SchemeConfig::parse(scheme)
            .with_context(|| format!("Invalid allowed host scheme {scheme:?}"))?;
        let host =
            HostConfig::parse(host).with_context(|| format!("Invalid allowed host {host:?}"))?;

        Ok(Self {
            scheme,
            host,
            port,
            original,
        })
    }

    pub fn scheme(&self) -> &SchemeConfig {
        &self.scheme
    }

    pub fn host(&self) -> &HostConfig {
        &self.host
    }

    pub fn port(&self) -> &PortConfig {
        &self.port
    }

    /// Returns true if this config is for service chaining requests.
    pub fn is_for_service_chaining(&self) -> bool {
        self.host.is_for_service_chaining()
    }

    /// Returns true if the given URL is allowed.
    fn allows(&self, url: &OutboundUrl) -> bool {
        self.scheme.allows(&url.scheme)
            && self.host.allows(&url.host)
            && self.port.allows(url.port, &url.scheme)
    }

    /// Returns true if relative ("self") requests to any of the given schemes
    /// are allowed.
    fn allows_relative(&self, schemes: &[&str]) -> bool {
        schemes.iter().any(|s| self.scheme.allows(s)) && self.host.allows_relative()
    }
}

impl PartialEq for AllowedHostConfig {
    fn eq(&self, other: &Self) -> bool {
        self.scheme == other.scheme && self.host == other.host && self.port == other.port
    }
}

impl std::fmt::Display for AllowedHostConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.original)
    }
}

/// Represents the scheme part of an allowed_outbound_hosts item.
#[derive(PartialEq, Eq, Debug, Clone)]
pub enum SchemeConfig {
    /// Any scheme is allowed: `*://`
    Any,
    /// Any scheme is allowed: `*://`
    List(Vec<String>),
}

impl SchemeConfig {
    /// Parses the scheme part of an allowed_outbound_hosts item.
    fn parse(scheme: &str) -> anyhow::Result<Self> {
        if scheme == "*" {
            return Ok(Self::Any);
        }

        if scheme.starts_with('{') {
            anyhow::bail!("scheme lists are not supported")
        }

        if scheme.chars().any(|c| !c.is_alphabetic()) {
            anyhow::bail!("only alphabetic characters are allowed");
        }

        Ok(Self::List(vec![scheme.into()]))
    }

    /// Returns true if any scheme is allowed (i.e. `*://`).
    pub fn allows_any(&self) -> bool {
        matches!(self, Self::Any)
    }

    /// Returns true if the given scheme is allowed.
    fn allows(&self, scheme: &str) -> bool {
        match self {
            SchemeConfig::Any => true,
            SchemeConfig::List(l) => l.iter().any(|s| s.as_str() == scheme),
        }
    }
}

/// Represents the host part of an allowed_outbound_hosts item.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum HostConfig {
    Any,
    AnySubdomain(String),
    ToSelf,
    Literal(Host),
    Cidr(ip_network::IpNetwork),
}

impl HostConfig {
    /// Parses the host part of an allowed_outbound_hosts item.
    fn parse(mut host: &str) -> anyhow::Result<Self> {
        host = host.trim();
        if host == "*" {
            return Ok(Self::Any);
        }

        if host == "self" || host == "self.alt" {
            return Ok(Self::ToSelf);
        }

        if host.starts_with('{') {
            ensure!(host.ends_with('}'));
            bail!("host lists are not yet supported")
        }

        if let Ok(net) = ip_network::IpNetwork::from_str_truncate(host) {
            return Ok(Self::Cidr(net));
        }

        host = host.strip_suffix('/').unwrap_or(host);
        if host.contains('/') {
            bail!("must not include a path");
        }

        if let Some(domain) = host.strip_prefix("*.") {
            if domain.contains('*') {
                bail!("wildcards are allowed only as prefixes");
            }
            let domain = Host::parse(domain)
                .with_context(|| format!("invalid wildcard host \"*.{domain}\""))?;
            let Host::Domain(domain) = domain else {
                bail!("wildcard suffix must be a domain");
            };
            return Ok(Self::AnySubdomain(format!(".{domain}")));
        }

        if host.contains('*') {
            bail!("wildcards are allowed only as subdomains");
        }

        Self::literal(host)
    }

    /// Returns a HostConfig from the given literal host name.
    fn literal(host: &str) -> anyhow::Result<Self> {
        Ok(Self::Literal(Host::parse(host)?))
    }

    /// Returns true if the given host is allowed.
    fn allows(&self, host: &str) -> bool {
        let host: Host = match Host::parse(host) {
            Ok(host) => host,
            Err(err) => {
                tracing::warn!(?err, "invalid host in HostConfig::allows");
                return false;
            }
        };
        match (self, host) {
            (HostConfig::Any, _) => true,
            (HostConfig::AnySubdomain(suffix), Host::Domain(domain)) => domain.ends_with(suffix),
            (HostConfig::Literal(literal), host) => host == *literal,
            (HostConfig::Cidr(c), Host::Ipv4(ip)) => c.contains(ip),
            (HostConfig::Cidr(c), Host::Ipv6(ip)) => c.contains(ip),
            // AnySubdomain only matches domains
            (HostConfig::AnySubdomain(_), _) => false,
            // Cidr doesn't match domains
            (HostConfig::Cidr(_), Host::Domain(_)) => false,
            // ToSelf is checked separately with allow_relative
            (HostConfig::ToSelf, _) => false,
        }
    }

    /// Returns true if relative ("self") requests are allowed.
    fn allows_relative(&self) -> bool {
        matches!(self, Self::Any | Self::ToSelf)
    }

    /// Returns true if this config is for service chaining requests.
    fn is_for_service_chaining(&self) -> bool {
        match self {
            Self::Literal(Host::Domain(domain)) => domain.ends_with(SERVICE_CHAINING_DOMAIN_SUFFIX),
            Self::AnySubdomain(suffix) => suffix == SERVICE_CHAINING_DOMAIN_SUFFIX,
            _ => false,
        }
    }
}

/// Represents the port part of an allowed_outbound_hosts item.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum PortConfig {
    Any,
    List(Vec<IndividualPortConfig>),
}

impl PortConfig {
    /// Parses the port part of an allowed_outbound_hosts item.
    fn parse(port: &str, scheme: &str) -> anyhow::Result<PortConfig> {
        if port.is_empty() {
            return well_known_port(scheme)
                .map(|p| PortConfig::List(vec![IndividualPortConfig::Port(p)]))
                .with_context(|| format!("no port was provided and the scheme {scheme:?} does not have a known default port number"));
        }
        if port == "*" {
            return Ok(PortConfig::Any);
        }

        if port.starts_with('{') {
            // TODO:
            bail!("port lists are not yet supported")
        }

        let port = IndividualPortConfig::parse(port)?;

        Ok(Self::List(vec![port]))
    }

    /// Returns true if the given port (or scheme-default port) is allowed.
    fn allows(&self, port: Option<u16>, scheme: &str) -> bool {
        match self {
            PortConfig::Any => true,
            PortConfig::List(l) => {
                let port = match port.or_else(|| well_known_port(scheme)) {
                    Some(p) => p,
                    None => return false,
                };
                l.iter().any(|p| p.allows(port))
            }
        }
    }
}

/// Represents a single port specifier in an allowed_outbound_hosts item.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum IndividualPortConfig {
    Port(u16),
    Range(Range<u16>),
}

impl IndividualPortConfig {
    /// Parses the a single port specifier in an allowed_outbound_hosts item.
    fn parse(port: &str) -> anyhow::Result<Self> {
        if let Some((start, end)) = port.split_once("..") {
            let start = start
                .parse()
                .with_context(|| format!("port range {port:?} contains non-number"))?;
            let end = end
                .parse()
                .with_context(|| format!("port range {port:?} contains non-number"))?;
            return Ok(Self::Range(start..end));
        }
        Ok(Self::Port(port.parse().with_context(|| {
            format!("port {port:?} is not a number")
        })?))
    }

    /// Returns true if the given port is allowed.
    fn allows(&self, port: u16) -> bool {
        match self {
            IndividualPortConfig::Port(p) => p == &port,
            IndividualPortConfig::Range(r) => r.contains(&port),
        }
    }
}

/// Returns a well-known default port for the given URL scheme.
fn well_known_port(scheme: &str) -> Option<u16> {
    match scheme {
        "postgres" => Some(5432),
        "mysql" => Some(3306),
        "redis" => Some(6379),
        "mqtt" => Some(1883),
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

/// Holds a single allowed_outbound_hosts item, either parsed or as an
/// unresolved template.
enum PartialAllowedHostConfig {
    Exact(AllowedHostConfig),
    Unresolved(spin_expressions::Template),
}

impl PartialAllowedHostConfig {
    /// Returns this config, resolving any template with the given resolver.
    fn resolve(self, resolver: &impl SyncResolver) -> anyhow::Result<Option<AllowedHostConfig>> {
        match self {
            Self::Exact(h) => Ok(Some(h)),
            Self::Unresolved(t) => {
                let resolved = resolver.resolve_template(&t)?;
                Self::parse_or_skip(&resolved)
            }
        }
    }

    /// Validates this config. Only templates that can be resolved with default
    /// values from the given resolver will be fully validated.
    fn validate(&self, resolver: &impl SyncResolver) -> anyhow::Result<()> {
        if let Self::Unresolved(template) = self {
            let Ok(resolved) = resolver.resolve_template(template) else {
                // We're missing a default value so we can't validate further
                return Ok(());
            };

            Self::parse_or_skip(&resolved).with_context(|| {
                let template_str = template.to_string();
                format!("using default variable value(s) with template {template_str:?} results in invalid config {resolved:?}")
            })?;
        }
        Ok(())
    }

    /// This should be used ONLY for resolutions involved variable
    /// substitution (which is why it is here rather than on AllowedHostConfig).
    /// An empty literal remains an error: this allows us to be forgiving if
    /// an empty variable results in an empty resolution.
    fn parse_or_skip(resolved: &str) -> anyhow::Result<Option<AllowedHostConfig>> {
        // An empty variable could result in an empty host. We
        // ignore these, so as to support an "optional endpoint"
        // scenario.
        // TODO: consider if we want other schemes too?
        if resolved.is_empty() || resolved == "http://" || resolved == "https://" {
            Ok(None)
        } else {
            AllowedHostConfig::parse(resolved).map(Some)
        }
    }
}

/// Represents an allowed_outbound_hosts config.
#[derive(PartialEq, Eq, Debug, Clone)]
pub enum AllowedHostsConfig {
    All,
    SpecificHosts(Vec<AllowedHostConfig>),
}

impl AllowedHostsConfig {
    /// Parses the given allowed_outbound_hosts values, resolving any templates
    /// with the given resolver.
    pub fn parse<S: AsRef<str>>(
        hosts: &[S],
        resolver: &impl SyncResolver,
        component_ids: &[String],
    ) -> anyhow::Result<AllowedHostsConfig> {
        let partial = Self::parse_partial(hosts)?;
        let allowed = partial
            .into_iter()
            .flat_map(|p| p.resolve(resolver).transpose())
            .collect::<anyhow::Result<Vec<_>>>()?;
        let allowed = Self::expand_wildcard_service_chaining(allowed, component_ids);
        Ok(Self::SpecificHosts(allowed))
    }

    /// Validates the given allowed_outbound_hosts values with the given resolver.
    pub fn validate<S: AsRef<str>>(
        hosts: &[S],
        resolver: &impl SyncResolver,
    ) -> anyhow::Result<()> {
        for partial in Self::parse_partial(hosts)? {
            partial.validate(resolver)?;
        }
        Ok(())
    }

    /// Parse the given allowed_outbound_hosts values with deferred parsing of
    /// templated values.
    fn parse_partial<S: AsRef<str>>(hosts: &[S]) -> anyhow::Result<Vec<PartialAllowedHostConfig>> {
        if hosts.len() == 1 && hosts[0].as_ref() == "insecure:allow-all" {
            bail!(
                "'insecure:allow-all' is not allowed - use '*://*:*' instead if you really want to allow all outbound traffic'"
            )
        }
        let mut allowed = Vec::with_capacity(hosts.len());
        for host in hosts {
            let template = spin_expressions::Template::new(host.as_ref())?;
            if template.is_literal() {
                allowed.push(PartialAllowedHostConfig::Exact(AllowedHostConfig::parse(
                    host.as_ref(),
                )?));
            } else {
                allowed.push(PartialAllowedHostConfig::Unresolved(template));
            }
        }
        Ok(allowed)
    }

    fn expand_wildcard_service_chaining(
        hosts: Vec<AllowedHostConfig>,
        component_ids: &[String],
    ) -> Vec<AllowedHostConfig> {
        let expand_one = |host: AllowedHostConfig| match host.host() {
            HostConfig::AnySubdomain(domain) if domain == SERVICE_CHAINING_DOMAIN_SUFFIX => {
                let expanded_domains = component_ids
                    .iter()
                    .map(|c| format!("{c}{SERVICE_CHAINING_DOMAIN_SUFFIX}"));
                let expanded_hosts = expanded_domains.map(|d| {
                    let mut hh = host.clone();
                    hh.host = HostConfig::Literal(url::Host::Domain(d));
                    hh
                });
                expanded_hosts.collect()
            }
            _ => vec![host],
        };

        hosts.into_iter().flat_map(expand_one).collect()
    }

    /// Returns true if the given url is allowed.
    pub fn allows(&self, url: &OutboundUrl) -> bool {
        match self {
            AllowedHostsConfig::All => true,
            AllowedHostsConfig::SpecificHosts(hosts) => hosts.iter().any(|h| h.allows(url)),
        }
    }

    /// Returns true if relative ("self") requests to any of the given schemes
    /// are allowed.
    pub fn allows_relative_url(&self, schemes: &[&str]) -> bool {
        match self {
            AllowedHostsConfig::All => true,
            AllowedHostsConfig::SpecificHosts(hosts) => {
                hosts.iter().any(|h| h.allows_relative(schemes))
            }
        }
    }
}

impl Default for AllowedHostsConfig {
    fn default() -> Self {
        Self::SpecificHosts(Vec::new())
    }
}

/// A parsed URL used for outbound networking.
#[derive(Debug, Clone)]
pub struct OutboundUrl {
    scheme: String,
    host: String,
    port: Option<u16>,
    original: String,
}

impl OutboundUrl {
    /// Parses a URL.
    ///
    /// If parsing `url` fails because `url` has no scheme, `{scheme}://` is
    /// prepended to `url` and parsing is tried again. (If `url` *does* have a scheme
    /// and parsing fails, then there is no retry.)
    pub fn parse(url: impl Into<String>, scheme: &str) -> anyhow::Result<Self> {
        let url = url.into();

        let parsed = match url::Url::parse(&url) {
            Ok(url) if url.has_host() => Ok(url),
            first_try if has_scheme(&url) => first_try.map_err(|e| e.into()),
            first_try => {
                let second_try: anyhow::Result<url::Url> = format!("{scheme}://{url}")
                    .as_str()
                    .try_into()
                    .context("could not convert into a url");
                match (second_try, first_try.map_err(|e| e.into())) {
                    (Ok(u), _) => Ok(u),
                    // Return an error preferring the error from the first attempt if present
                    (_, Err(e)) | (Err(e), _) => Err(e),
                }
            }
        }?;

        Ok(Self {
            scheme: parsed.scheme().to_string(),
            host: parsed
                .host()
                .with_context(|| format!("{url:?} does not have a host component"))?
                .to_string(),
            port: parsed.port(),
            original: url,
        })
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    pub fn authority(&self) -> String {
        if let Some(port) = self.port {
            format!("{}:{port}", self.host)
        } else {
            self.host.clone()
        }
    }
}

impl std::fmt::Display for OutboundUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.original)
    }
}

/// Checks if the host is a service chaining host.
pub fn is_service_chaining_host(host: &str) -> bool {
    parse_service_chaining_host(host).is_some()
}

/// Parses a service chaining target from a URL.
pub fn parse_service_chaining_target(url: &http::Uri) -> Option<String> {
    let host = url.authority().map(|a| a.host().trim())?;
    parse_service_chaining_host(host)
}

fn parse_service_chaining_host(host: &str) -> Option<String> {
    let authority: http::uri::Authority = host.parse().ok()?;
    let host = authority.host();

    let (first, rest) = host.split_once('.')?;

    if rest == SERVICE_CHAINING_DOMAIN {
        Some(first.to_owned())
    } else {
        None
    }
}

fn has_scheme(url: &str) -> bool {
    // Like `url::Url::parse`, ignore ASCII tabs and newlines.
    let url = url.replace(['\t', '\n', '\r'], "");
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };

    let is_scheme_like = !scheme.contains(['/', '?', '#']); // TODO: could be stricter?
    let is_path_like = rest.starts_with('/');

    is_scheme_like && is_path_like
}

#[cfg(test)]
mod test {
    impl AllowedHostConfig {
        fn new(scheme: SchemeConfig, host: HostConfig, port: PortConfig) -> Self {
            Self {
                scheme,
                host,
                port,
                original: String::new(),
            }
        }
    }

    impl SchemeConfig {
        fn new(scheme: &str) -> Self {
            Self::List(vec![scheme.into()])
        }
    }

    impl HostConfig {
        fn subdomain(domain: &str) -> Self {
            Self::AnySubdomain(format!(".{domain}"))
        }
    }

    impl PortConfig {
        fn new(port: u16) -> Self {
            Self::List(vec![IndividualPortConfig::Port(port)])
        }

        fn range(port: Range<u16>) -> Self {
            Self::List(vec![IndividualPortConfig::Range(port)])
        }
    }

    #[derive(Default)]
    struct DummyResolver {
        variables: std::collections::HashMap<String, String>,
    }

    impl SyncResolver for DummyResolver {
        fn resolve_variable(&self, key: &str) -> spin_expressions::Result<String> {
            self.variables
                .get(key)
                .cloned()
                .ok_or(spin_expressions::Error::InvalidName(key.to_string()))
        }
    }

    fn dummy_resolver() -> impl SyncResolver {
        DummyResolver::default()
    }

    fn populated_resolver(values: &[(&str, &str)]) -> impl SyncResolver {
        let variables = values
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();

        DummyResolver { variables }
    }

    fn empty_values_resolver() -> impl SyncResolver {
        populated_resolver(&[("one", ""), ("two", "")])
    }

    use ip_network::{IpNetwork, Ipv4Network, Ipv6Network};

    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn outbound_url_handles_at_in_paths() {
        let url = "https://example.com/file@0.1.0.json";
        let url = OutboundUrl::parse(url, "https").expect("should have parsed url");
        assert_eq!("example.com", url.host);

        let url = "https://user:password@example.com/file@0.1.0.json";
        let url = OutboundUrl::parse(url, "https").expect("should have parsed url");
        assert_eq!("example.com", url.host);

        let url = "https://user:pass%23word@example.com/file@0.1.0.json";
        let url = OutboundUrl::parse(url, "https").expect("should have parsed url");
        assert_eq!("example.com", url.host);

        let url = "https://user:password@example.com";
        let url = OutboundUrl::parse(url, "https").expect("should have parsed url");
        assert_eq!("example.com", url.host);
    }

    #[test]
    fn parse_url_handles_disguised_authority() {
        let disguised = "https://evil.com#@allowed.com";
        let url = OutboundUrl::parse(disguised, "https").expect("should have parsed disguised URL");
        assert_eq!("evil.com", url.host);

        let disguised = "https://evil.com?@allowed.com";
        let url = OutboundUrl::parse(disguised, "https").expect("should have parsed disguised URL");
        assert_eq!("evil.com", url.host);

        let disguised = "https://evil.com#not@allowed.com";
        let url = OutboundUrl::parse(disguised, "https").expect("should have parsed disguised URL");
        assert_eq!("evil.com", url.host);

        let disguised = "https://evil.com?not@allowed.com";
        let url = OutboundUrl::parse(disguised, "https").expect("should have parsed disguised URL");
        assert_eq!("evil.com", url.host);
    }

    #[test]
    fn test_allowed_hosts_accepts_url_without_port() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("spin.fermyon.dev").unwrap(),
                PortConfig::new(80)
            ),
            AllowedHostConfig::parse("http://spin.fermyon.dev").unwrap()
        );

        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                // Trailing slash is removed
                HostConfig::literal("spin.fermyon.dev").unwrap(),
                PortConfig::new(80)
            ),
            AllowedHostConfig::parse("http://spin.fermyon.dev/").unwrap()
        );

        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("https"),
                HostConfig::literal("spin.fermyon.dev").unwrap(),
                PortConfig::new(443)
            ),
            AllowedHostConfig::parse("https://spin.fermyon.dev").unwrap()
        );
    }

    #[test]
    fn test_allowed_hosts_accepts_url_with_port() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("spin.fermyon.dev").unwrap(),
                PortConfig::new(4444)
            ),
            AllowedHostConfig::parse("http://spin.fermyon.dev:4444").unwrap()
        );
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("spin.fermyon.dev").unwrap(),
                PortConfig::new(4444)
            ),
            AllowedHostConfig::parse("http://spin.fermyon.dev:4444/").unwrap()
        );
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("https"),
                HostConfig::literal("spin.fermyon.dev").unwrap(),
                PortConfig::new(5555)
            ),
            AllowedHostConfig::parse("https://spin.fermyon.dev:5555").unwrap()
        );
    }

    #[test]
    fn test_allowed_hosts_accepts_url_with_port_range() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("spin.fermyon.dev").unwrap(),
                PortConfig::range(4444..5555)
            ),
            AllowedHostConfig::parse("http://spin.fermyon.dev:4444..5555").unwrap()
        );
    }

    #[test]
    fn test_allowed_hosts_does_not_accept_plain_host_without_port() {
        assert!(AllowedHostConfig::parse("spin.fermyon.dev").is_err());
    }

    #[test]
    fn test_allowed_hosts_does_not_accept_plain_host_without_scheme() {
        assert!(AllowedHostConfig::parse("spin.fermyon.dev:80").is_err());
    }

    #[test]
    fn test_allowed_hosts_accepts_host_with_glob_scheme() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::Any,
                HostConfig::literal("spin.fermyon.dev").unwrap(),
                PortConfig::new(7777)
            ),
            AllowedHostConfig::parse("*://spin.fermyon.dev:7777").unwrap()
        )
    }

    #[test]
    fn test_allowed_hosts_accepts_self() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::ToSelf,
                PortConfig::new(80)
            ),
            AllowedHostConfig::parse("http://self").unwrap()
        );
    }

    #[test]
    fn test_allowed_hosts_accepts_localhost_addresses() {
        assert!(AllowedHostConfig::parse("localhost").is_err());
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("localhost").unwrap(),
                PortConfig::new(80)
            ),
            AllowedHostConfig::parse("http://localhost").unwrap()
        );
        assert!(AllowedHostConfig::parse("localhost:3001").is_err());
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("localhost").unwrap(),
                PortConfig::new(3001)
            ),
            AllowedHostConfig::parse("http://localhost:3001").unwrap()
        );
    }

    #[test]
    fn test_allowed_hosts_accepts_subdomain_wildcards() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::subdomain("example.com"),
                PortConfig::new(80)
            ),
            AllowedHostConfig::parse("http://*.example.com").unwrap()
        );
    }

    #[test]
    fn test_allowed_hosts_accepts_ip_addresses() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("192.168.1.1").unwrap(),
                PortConfig::new(80)
            ),
            AllowedHostConfig::parse("http://192.168.1.1").unwrap()
        );
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("192.168.1.1").unwrap(),
                PortConfig::new(3002)
            ),
            AllowedHostConfig::parse("http://192.168.1.1:3002").unwrap()
        );
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("[::1]").unwrap(),
                PortConfig::new(8001)
            ),
            AllowedHostConfig::parse("http://[::1]:8001").unwrap()
        );

        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("[::1]").unwrap(),
                PortConfig::new(80)
            ),
            AllowedHostConfig::parse("http://[::1]").unwrap()
        );
    }

    #[test]
    fn test_allowed_hosts_accepts_ip_cidr() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::Any,
                HostConfig::Cidr(IpNetwork::V4(
                    Ipv4Network::new(Ipv4Addr::new(127, 0, 0, 0), 24).unwrap()
                )),
                PortConfig::new(80)
            ),
            AllowedHostConfig::parse("*://127.0.0.0/24:80").unwrap()
        );
        assert!(AllowedHostConfig::parse("*://127.0.0.0/24").is_err());
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::Any,
                HostConfig::Cidr(IpNetwork::V6(
                    Ipv6Network::new(Ipv6Addr::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8).unwrap()
                )),
                PortConfig::new(80)
            ),
            AllowedHostConfig::parse("*://ff00::/8:80").unwrap()
        );
    }

    #[test]
    fn test_allowed_hosts_rejects_path() {
        // An empty path is allowed
        assert!(AllowedHostConfig::parse("http://spin.fermyon.dev/").is_ok());
        // All other paths are not allowed
        assert!(AllowedHostConfig::parse("http://spin.fermyon.dev/a").is_err());
        assert!(AllowedHostConfig::parse("http://spin.fermyon.dev:6666/a/b").is_err());
        assert!(AllowedHostConfig::parse("http://*.fermyon.dev/a").is_err());
    }

    #[test]
    fn test_allowed_hosts_respects_allow_all() {
        assert!(
            AllowedHostsConfig::parse(&["insecure:allow-all"], &dummy_resolver(), &[]).is_err()
        );
        assert!(
            AllowedHostsConfig::parse(
                &["spin.fermyon.dev", "insecure:allow-all"],
                &dummy_resolver(),
                &[]
            )
            .is_err()
        );
    }

    #[test]
    fn test_allowed_all_globs() {
        assert_eq!(
            AllowedHostConfig::new(SchemeConfig::Any, HostConfig::Any, PortConfig::Any),
            AllowedHostConfig::parse("*://*:*").unwrap()
        );
    }

    #[test]
    fn test_missing_scheme() {
        assert!(AllowedHostConfig::parse("example.com").is_err());
    }

    #[test]
    fn test_allowed_hosts_can_be_specific() {
        let allowed = AllowedHostsConfig::parse(
            &["*://spin.fermyon.dev:443", "http://example.com:8383"],
            &dummy_resolver(),
            &[],
        )
        .unwrap();
        assert!(
            allowed.allows(&OutboundUrl::parse("http://example.com:8383/foo/bar", "http").unwrap())
        );
        // Allow urls with and without a trailing slash
        assert!(allowed.allows(&OutboundUrl::parse("https://spin.fermyon.dev", "https").unwrap()));
        assert!(allowed.allows(&OutboundUrl::parse("https://spin.fermyon.dev/", "https").unwrap()));
        assert!(!allowed.allows(&OutboundUrl::parse("http://example.com/", "http").unwrap()));
        assert!(!allowed.allows(&OutboundUrl::parse("http://google.com/", "http").unwrap()));
        assert!(allowed.allows(&OutboundUrl::parse("spin.fermyon.dev:443", "https").unwrap()));
        assert!(allowed.allows(&OutboundUrl::parse("example.com:8383", "http").unwrap()));
    }

    #[test]
    fn test_allowed_hosts_with_trailing_slash() {
        let allowed =
            AllowedHostsConfig::parse(&["https://my.api.com/"], &dummy_resolver(), &[]).unwrap();
        assert!(allowed.allows(&OutboundUrl::parse("https://my.api.com", "https").unwrap()));
        assert!(allowed.allows(&OutboundUrl::parse("https://my.api.com/", "https").unwrap()));
    }

    #[test]
    fn test_allowed_hosts_can_be_subdomain_wildcards() {
        let allowed = AllowedHostsConfig::parse(
            &["http://*.example.com", "http://*.example2.com:8383"],
            &dummy_resolver(),
            &[],
        )
        .unwrap();
        assert!(
            allowed.allows(&OutboundUrl::parse("http://a.example.com/foo/bar", "http").unwrap())
        );
        assert!(
            allowed.allows(&OutboundUrl::parse("http://a.b.example.com/foo/bar", "http").unwrap())
        );
        assert!(
            allowed.allows(
                &OutboundUrl::parse("http://a.b.example2.com:8383/foo/bar", "http").unwrap()
            )
        );
        assert!(
            !allowed
                .allows(&OutboundUrl::parse("http://a.b.example2.com/foo/bar", "http").unwrap())
        );
        assert!(
            !allowed.allows(&OutboundUrl::parse("http://example.com/foo/bar", "http").unwrap())
        );
        assert!(
            !allowed
                .allows(&OutboundUrl::parse("http://example.com:8383/foo/bar", "http").unwrap())
        );
        assert!(
            !allowed.allows(&OutboundUrl::parse("http://myexample.com/foo/bar", "http").unwrap())
        );
    }

    #[test]
    fn test_encoded_chars_in_db_password() {
        let allowed =
            AllowedHostsConfig::parse(&["mysql://xyz.com"], &dummy_resolver(), &[]).unwrap();
        assert!(
            allowed.allows(
                &OutboundUrl::parse("mysql://user%3Apass%23word@xyz.com", "mysql").unwrap()
            )
        );
        assert!(
            allowed.allows(&OutboundUrl::parse("user%3Apass%23word@xyz.com", "mysql").unwrap())
        );
    }

    #[test]
    fn test_cidr() {
        let allowed =
            AllowedHostsConfig::parse(&["*://127.0.0.1/24:63551"], &dummy_resolver(), &[]).unwrap();
        assert!(allowed.allows(&OutboundUrl::parse("tcp://127.0.0.1:63551", "tcp").unwrap()));
    }

    fn exact_host(ahc: &AllowedHostConfig) -> String {
        match ahc.host() {
            HostConfig::Literal(host) => host.to_string(),
            _ => panic!("expected host {:?} to be a literal", ahc.host()),
        }
    }

    #[test]
    fn expand_wildcard_service_chaining_lists_all_components() {
        let component_ids = ["first", "second", "third"]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
        let allowed = AllowedHostsConfig::parse(
            &["http://*.spin.internal"],
            &dummy_resolver(),
            &component_ids,
        )
        .unwrap();
        let AllowedHostsConfig::SpecificHosts(allowed) = allowed else {
            panic!("expanded AllowedHostsConfig should be specific hosts");
        };

        assert_eq!(3, allowed.len());

        assert_eq!("first.spin.internal", exact_host(&allowed[0]));
        assert_eq!("second.spin.internal", exact_host(&allowed[1]));
        assert_eq!("third.spin.internal", exact_host(&allowed[2]));
    }

    #[test]
    fn expand_wildcard_service_chaining_leaves_others_untouched() {
        let component_ids = ["first", "second", "third"]
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>();
        let allowed = AllowedHostsConfig::parse(
            &[
                "pg://localhost:5656",
                "http://*.spin.internal",
                "https://spinframework.dev",
            ],
            &dummy_resolver(),
            &component_ids,
        )
        .unwrap();
        let AllowedHostsConfig::SpecificHosts(allowed) = allowed else {
            panic!("expanded AllowedHostsConfig should be specific hosts");
        };

        assert_eq!(5, allowed.len());

        assert_eq!("localhost", exact_host(&allowed[0]));
        assert_eq!("first.spin.internal", exact_host(&allowed[1]));
        assert_eq!("second.spin.internal", exact_host(&allowed[2]));
        assert_eq!("third.spin.internal", exact_host(&allowed[3]));
        assert_eq!("spinframework.dev", exact_host(&allowed[4]));
    }

    #[test]
    fn allowed_hosts_ignores_empty_due_to_empty_variables() {
        let resolver = empty_values_resolver();
        let hosts = &["https://{{ one }}", "{{ two }}", "https://three"];

        let AllowedHostsConfig::SpecificHosts(allowed) =
            AllowedHostsConfig::parse(hosts, &resolver, &[]).expect("parse should have succeeded")
        else {
            panic!("expanded AllowedHostsConfig should be specific hosts");
        };

        assert_eq!(1, allowed.len());
        assert_eq!("three", exact_host(&allowed[0]));
    }

    #[test]
    fn valid_hosts_are_valid() {
        let resolver = dummy_resolver();
        let hosts = &["http://x.y", "*://my.db:*"];
        AllowedHostsConfig::validate(hosts, &resolver).expect("valid hosts should be valid");
    }

    #[test]
    fn invalid_hosts_are_invalid() {
        let resolver = dummy_resolver();
        let hosts = &["http://x.y", "zootle! wurdl!", "}{ !!**"];
        AllowedHostsConfig::validate(hosts, &resolver)
            .expect_err("invalid hosts should be invalid");
    }

    #[test]
    fn variables_make_hosts_valid() {
        let resolver = populated_resolver(&[("dbhost", "example.com"), ("dbport", "1234")]);
        let hosts = &["http://{{ dbhost }}", "http://{{ dbhost }}:{{ dbport }}"];
        AllowedHostsConfig::validate(hosts, &resolver).expect("happy variables make hosts valid");
    }

    #[test]
    fn bad_variables_make_hosts_invalid() {
        let resolver = populated_resolver(&[("dbhost", "zoinks, Scooby!")]);
        let hosts = &["http://{{ dbhost }}"];
        AllowedHostsConfig::validate(hosts, &resolver)
            .expect_err("bad variables make hosts invalid");
    }

    #[test]
    fn missing_variables_ignored_when_checking_validity() {
        let resolver = dummy_resolver();
        let hosts = &["http://{{ dbhost }}"];
        AllowedHostsConfig::validate(hosts, &resolver)
            .expect("missing variables errors should be deferred");
    }

    #[test]
    fn empty_resolutions_ignored_when_checking_validity() {
        let resolver = empty_values_resolver();
        let hosts = &["https://{{ one }}", "{{ two }}", "https://three"];
        AllowedHostsConfig::validate(hosts, &resolver)
            .expect("empty resolutions should ignored as valid");
    }

    #[test]
    fn ipv6_literal_without_port_uses_scheme_default() {
        for (input, host, port) in [
            ("http://[::1]", "[::1]", 80),
            ("https://[::1]", "[::1]", 443),
            ("http://[2001:db8::1]", "[2001:db8::1]", 80),
        ] {
            let scheme = input.split_once("://").unwrap().0;
            assert_eq!(
                AllowedHostConfig::new(
                    SchemeConfig::new(scheme),
                    HostConfig::literal(host).unwrap(),
                    PortConfig::new(port),
                ),
                AllowedHostConfig::parse(input).unwrap_or_else(|e| panic!("{input}: {e:?}")),
                "{input}"
            );
        }
    }

    #[test]
    fn ipv6_literal_with_explicit_port_still_parses() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("[2001:db8::1]").unwrap(),
                PortConfig::new(443),
            ),
            AllowedHostConfig::parse("http://[2001:db8::1]:443").unwrap()
        );
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("[::1]").unwrap(),
                PortConfig::Any,
            ),
            AllowedHostConfig::parse("http://[::1]:*").unwrap()
        );
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("[::1]").unwrap(),
                PortConfig::range(8000..9000),
            ),
            AllowedHostConfig::parse("http://[::1]:8000..9000").unwrap()
        );
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::Any,
                HostConfig::literal("[::1]").unwrap(),
                PortConfig::new(80),
            ),
            AllowedHostConfig::parse("*://[::1]:80").unwrap()
        );
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::literal("[::1]").unwrap(),
                PortConfig::new(8080),
            ),
            AllowedHostConfig::parse("http://[::1]:8080/").unwrap()
        );
    }

    #[test]
    fn cidr_without_port_uses_scheme_default() {
        for (input, cidr, port) in [
            ("http://ff00::/8", "ff00::/8", 80),
            ("https://2001:db8::/32", "2001:db8::/32", 443),
            ("http://::1/128", "::1/128", 80),
            ("http://10.0.0.0/8", "10.0.0.0/8", 80),
        ] {
            let scheme = input.split_once("://").unwrap().0;
            assert_eq!(
                AllowedHostConfig::new(
                    SchemeConfig::new(scheme),
                    HostConfig::Cidr(IpNetwork::from_str_truncate(cidr).unwrap()),
                    PortConfig::new(port),
                ),
                AllowedHostConfig::parse(input).unwrap_or_else(|e| panic!("{input}: {e:?}")),
                "{input}"
            );
        }
    }

    #[test]
    fn ipv6_cidr_with_explicit_port_still_parses() {
        assert_eq!(
            AllowedHostConfig::new(
                SchemeConfig::new("http"),
                HostConfig::Cidr(IpNetwork::from_str_truncate("2001:db8::/32").unwrap()),
                PortConfig::new(443),
            ),
            AllowedHostConfig::parse("http://2001:db8::/32:443").unwrap()
        );
    }

    #[test]
    fn rejects_malformed_ipv6_allowed_hosts() {
        for bad in [
            "http://[::1]/foo",
            "http://ff00::/8/extra",
            "http://[::1",
            "http://[::1]junk",
            "http://[::1]::80",
            "http://[v1.]",
            "[::1]",
            "[::1]:8080",
        ] {
            assert!(
                AllowedHostConfig::parse(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn ipv6_literal_allows_and_denies_requests() {
        let allowed = AllowedHostsConfig::parse(&["http://[::1]"], &dummy_resolver(), &[]).unwrap();
        assert!(allowed.allows(&OutboundUrl::parse("http://[::1]", "http").unwrap()));
        assert!(allowed.allows(&OutboundUrl::parse("http://[::1]/some/path", "http").unwrap()));
        assert!(allowed.allows(&OutboundUrl::parse("http://[::1]:80", "http").unwrap()));
        assert!(!allowed.allows(&OutboundUrl::parse("http://[::2]", "http").unwrap()));
        assert!(!allowed.allows(&OutboundUrl::parse("http://[::1]:81", "http").unwrap()));
    }

    #[test]
    fn ipv6_cidr_allows_addresses_in_range() {
        let allowed =
            AllowedHostsConfig::parse(&["http://2001:db8::/32"], &dummy_resolver(), &[]).unwrap();
        assert!(allowed.allows(&OutboundUrl::parse("http://[2001:db8::1]", "http").unwrap()));
        assert!(
            allowed.allows(&OutboundUrl::parse("http://[2001:db8:abcd::1]/x", "http").unwrap())
        );
        assert!(!allowed.allows(&OutboundUrl::parse("http://[2001:db9::1]", "http").unwrap()));
    }

    #[test]
    fn wildcard_subdomain_is_case_insensitive() {
        let allowed =
            AllowedHostsConfig::parse(&["http://*.Example.COM"], &dummy_resolver(), &[]).unwrap();
        assert!(allowed.allows(&OutboundUrl::parse("http://foo.example.com", "http").unwrap()));
        assert!(allowed.allows(&OutboundUrl::parse("http://a.b.example.com/x", "http").unwrap()));
        assert!(!allowed.allows(&OutboundUrl::parse("http://example.com", "http").unwrap()));
    }

    #[test]
    fn rejects_invalid_allowed_host_entries() {
        for bad in [
            "http://example.com:notaport",
            "http://example.com:8080..70000",
            "http://self:notaport",
            "http://self.alt:notaport",
            "http://*:notaport",
            "http://127.0.0.1:notaport",
            "http://[::1]:notaport",
            "http://*.example.com:notaport",
            "http://*.example.com:8080..",
            "http://*.example.com:8O8O",
            "http://example.com:8080/p",
            "http://*.example.com:8080/p",
            "http://*.example.com/p",
            "http://127.0.0.0/24/p",
            "http://[::1junk",
            "http://*.",
            "http://*.:8080",
            "example.com:8080",
            "http://example%.com",
            "http://example%2.com",
            "http://example%GG.com",
            "http://exa[mple.com",
            r"http://exa\mple.com",
            "http://example.com:80:90",
            "http://[vG.example]",
        ] {
            assert!(
                AllowedHostConfig::parse(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn invalid_explicit_port_reports_port_error() {
        for bad in [
            "http://example.com:99999",
            "http://[::1]:99999",
            "http://ff00::/8:99999",
            "http://*.example.com:99999",
        ] {
            let err = AllowedHostConfig::parse(bad).unwrap_err();
            assert_eq!(err.to_string(), "Invalid allowed host port \"99999\"");
        }
    }

    #[test]
    fn rejects_double_slash_paths() {
        for bad in [
            "http://example.com//",
            "http://*.example.com//",
            "http://self//",
            "http://[::1]//",
        ] {
            assert!(
                AllowedHostConfig::parse(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn rejects_wildcard_non_domain_suffixes() {
        for bad in [
            "http://*.127.0.0.1",
            "http://*.192.168.001.001",
            "http://*.[::1]",
            "http://*.[2001:db8::1]",
        ] {
            assert!(
                AllowedHostConfig::parse(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn recognises_service_chaining_hosts() -> anyhow::Result<()> {
        fn parse_service_chaining_url_str(s: &str) -> anyhow::Result<Option<String>> {
            let u: http::Uri = s.parse()?;
            Ok(parse_service_chaining_target(&u))
        }

        fn expect_okay(host: &str, expected: &str) -> anyhow::Result<()> {
            let url = format!("https://{host}");
            assert!(
                parse_service_chaining_url_str(&url)?.is_some_and(|t| t == expected),
                "{host} should be okay but failed PSCT"
            );
            assert!(
                is_service_chaining_host(host),
                "{host} should be okay but failed ISCH"
            );
            Ok(())
        }

        fn expect_not_okay(host: &str) -> anyhow::Result<()> {
            let url = format!("https://{host}");
            assert!(
                parse_service_chaining_url_str(&url)?.is_none(),
                "{host} should fail PSCT but passed"
            );
            assert!(
                !is_service_chaining_host(host),
                "{host} should fail ISCH but passed"
            );
            Ok(())
        }

        expect_okay("yes.spin.internal", "yes")?;
        expect_okay("yes.spin.internal:3000", "yes")?;
        expect_okay("user:pass@yes.spin.internal", "yes")?;
        expect_okay("user:pass@yes.spin.internal:3000", "yes")?;

        expect_not_okay("Crimes.Spin.Internal")?;
        expect_not_okay("crimes.spin.internal:pass@example.com")?;

        Ok(())
    }

    #[test]
    fn parse_url_does_not_retry_url_with_scheme() {
        for url in [
            "allowed.com://forbidden.com:x/",
            "127.0.0.1://forbidden.com/",
            "127.0.0.1:\t//forbidden.com/",
            "http://[::ffff:127.0.0.1%0]:8080/",
            "https://example.com:port/",
            "unix:///path/to/socket",
            "unix:/path/to/socket",
        ] {
            assert!(OutboundUrl::parse(url, "https").is_err(), "{url}");
        }
    }

    #[test]
    fn parse_url_retries_url_without_scheme() {
        for (url, host, port) in [
            ("localhost:6379", "localhost", Some(6379)),
            ("127.0.0.1:6379", "127.0.0.1", Some(6379)),
            ("[::1]:6379", "[::1]", Some(6379)),
            ("example.com", "example.com", None),
            (
                "user:password@example.com:6379/0",
                "example.com",
                Some(6379),
            ),
            (
                "example.com:6379/?next=redis://other",
                "example.com",
                Some(6379),
            ),
        ] {
            let parsed = OutboundUrl::parse(url, "redis").expect(url);
            assert_eq!("redis", parsed.scheme, "{url}");
            assert_eq!(host, parsed.host, "{url}");
            assert_eq!(port, parsed.port, "{url}");
        }
    }
}
