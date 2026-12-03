//! TOML configuration loaded from `$XDG_CONFIG_HOME/rphone/config.toml`
//! (falling back to `~/.config/rphone/config.toml`).
//!
//! Keys deliberately mirror pjsua options and Asterisk `pjsip.conf` endpoint
//! settings, and both `kebab-case` and `snake_case` spellings are accepted.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    #[serde(alias = "account")]
    pub accounts: Vec<Account>,
    #[serde(alias = "settings")]
    pub general: General,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct General {
    /// Redact credentials and request targets in the SIP message frame.
    #[serde(alias = "redact_trace", alias = "redact-trace")]
    pub redact_sip_trace: bool,
    /// Maximum number of SIP messages kept for scrollback.
    #[serde(alias = "sip-trace-capacity", alias = "trace-capacity")]
    pub sip_trace_capacity: usize,
    /// Play the ringer on this PulseAudio sink instead of the account's
    /// playback device.
    #[serde(alias = "ring-dev")]
    pub ring_dev: Option<DeviceSel>,
    /// Append SIP messages and events to rphone-sip.log / rphone-events.log
    /// in `$XDG_STATE_HOME/rphone`
    /// (default `~/.local/state/rphone`).
    #[serde(alias = "log-files")]
    pub log_files: bool,
    /// Record every call to a two-channel WAV (left: us, right: the far end)
    /// in `$XDG_STATE_HOME/rphone/recordings`.
    #[serde(alias = "record-calls")]
    pub record_calls: bool,
}

impl Default for General {
    fn default() -> Self {
        Self {
            redact_sip_trace: false,
            sip_trace_capacity: 2000,
            ring_dev: None,
            log_files: true,
            record_calls: false,
        }
    }
}

/// Audio device selector: a PulseAudio index (as shown by `pactl list short
/// sinks` / `rphone --list-devices`) or a device name. Negative indices mean
/// "default device", matching pjsua's `-1`.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum DeviceSel {
    Index(i64),
    Name(String),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl OneOrMany {
    pub fn first(&self) -> Option<&str> {
        match self {
            Self::One(s) => Some(s.as_str()),
            Self::Many(v) => v.first().map(String::as_str),
        }
    }
}

/// AMR-WB bandwidth-efficient / octet-aligned payload types (rvoip's numbering).
pub const AMR_WB_BE: u8 = 104;
pub const AMR_WB_OA: u8 = 105;
/// Offered when `allow` is not set: HD voice first, then G.711, then DTMF.
pub const DEFAULT_CODECS: [u8; 5] = [AMR_WB_BE, AMR_WB_OA, 8, 0, 101];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Udp,
    Tcp,
    Tls,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Udp => "UDP",
            Self::Tcp => "TCP",
            Self::Tls => "TLS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SrtpPolicy {
    Off,
    Optional,
    Mandatory,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Account {
    /// Display name used in the account list.
    pub name: String,
    /// Account address of record, e.g. `sip:1001@example.com` (pjsua `id`).
    #[serde(alias = "aor", alias = "from_user")]
    pub id: String,
    /// Registrar URI (pjsua `registrar`, pjsip `server_uri`).
    #[serde(alias = "server_uri", alias = "server-uri")]
    pub registrar: String,
    /// Digest realm. rvoip answers whatever realm the server challenges
    /// with, so this is informational.
    #[serde(default)]
    #[allow(dead_code)]
    pub realm: Option<String>,
    /// Digest auth username (pjsua `username`).
    #[serde(alias = "auth_username", alias = "auth-username")]
    pub username: String,
    pub password: String,
    /// Local SIP port (pjsua `local-port`).
    #[serde(default, alias = "local_port", alias = "local-port")]
    pub local_port: Option<u16>,
    /// PulseAudio source for the microphone (pjsua `capture-dev`).
    #[serde(default, alias = "capture_dev", alias = "capture-dev")]
    pub capture_dev: Option<DeviceSel>,
    /// PulseAudio sink for the call audio (pjsua `playback-dev`).
    #[serde(default, alias = "playback_dev", alias = "playback-dev")]
    pub playback_dev: Option<DeviceSel>,
    /// `udp`, `tcp` or `tls`. Defaults to the registrar's `;transport=`
    /// parameter, then UDP.
    #[serde(default)]
    pub transport: Option<String>,
    /// STUN server(s) (pjsua `stun-srv`). Only the first is used.
    #[serde(default, alias = "stun_srv", alias = "stun-srv", alias = "stun_server")]
    pub stun_srv: Option<OneOrMany>,
    /// Outbound proxy (pjsua `proxy`, pjsip `outbound_proxy`).
    #[serde(default, alias = "proxy", alias = "outbound_proxy", alias = "outbound-proxy")]
    pub outbound_proxy: Option<String>,
    /// Registration expiry in seconds (pjsua `reg-timeout`, pjsip `expiration`).
    #[serde(default, alias = "reg-timeout", alias = "reg_timeout", alias = "expiration")]
    pub expires: Option<u32>,
    /// pjsua `use-srtp`: 0 disabled, 1 optional, 2 mandatory.
    #[serde(default, alias = "use_srtp", alias = "use-srtp")]
    pub use_srtp: Option<u8>,
    /// pjsua `srtp-secure`: accepted, not used.
    #[serde(default, alias = "srtp_secure", alias = "srtp-secure")]
    #[allow(dead_code)]
    pub srtp_secure: Option<u8>,
    /// pjsip `media_encryption`: `no`, `sdes` (`dtls` is not supported).
    #[serde(default, alias = "media-encryption")]
    pub media_encryption: Option<String>,
    /// pjsip `from_domain`: overrides the host part of the From URI.
    #[serde(default, alias = "from-domain")]
    pub from_domain: Option<String>,
    /// pjsua `tls-*`/pjsip `method`: accepted, not configurable in rvoip.
    #[serde(default)]
    pub method: Option<String>,
    /// pjsip `cipher`: accepted, not configurable in rvoip.
    #[serde(default)]
    pub cipher: Option<String>,
    /// Extra CA bundle (PEM) to trust for SIP TLS (pjsua `tls-ca-file`, pjsip `ca_list_file`).
    #[serde(default, alias = "tls-ca-file", alias = "ca_list_file", alias = "ca-list-file")]
    pub tls_ca_file: Option<PathBuf>,
    /// pjsip `allow`: codec preference list, e.g. `["g722", "pcma", "pcmu"]`
    /// or `"opus,alaw,ulaw"`. telephone-event is always added.
    #[serde(default, alias = "codecs")]
    pub allow: Option<OneOrMany>,
    /// pjsip `dtmf_mode`:`rfc4733` (default, RTP events) or `info` (SIP INFO).
    #[serde(default, alias = "dtmf-mode")]
    pub dtmf_mode: Option<String>,
    /// pjsip `100rel`: `no`, `yes` (advertise `Supported: 100rel`) or
    /// `required`. Defaults to `no` on TLS, `yes` otherwise.
    #[serde(default, rename = "100rel", alias = "use_100rel", alias = "use-100rel")]
    pub use_100rel: Option<String>,
}

/// RFC 3262 reliable provisional responses policy for outgoing INVITEs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rel100 {
    No,
    Yes,
    Required,
}

impl Account {
    pub fn transport(&self) -> Result<Transport> {
        let explicit = self.transport.as_deref().map(str::to_ascii_lowercase);
        let from_uri = uri_param(&self.registrar, "transport").map(|t| t.to_ascii_lowercase());
        let sips = self.registrar.to_ascii_lowercase().starts_with("sips:");
        match explicit.or(from_uri).as_deref() {
            Some("udp") => Ok(Transport::Udp),
            Some("tcp") => Ok(Transport::Tcp),
            Some("tls") => Ok(Transport::Tls),
            None if sips => Ok(Transport::Tls),
            None => Ok(Transport::Udp),
            Some(other) => bail!("account '{}': unsupported transport '{other}'", self.name),
        }
    }

    pub fn srtp(&self) -> SrtpPolicy {
        match self.use_srtp {
            Some(0) => SrtpPolicy::Off,
            Some(1) => SrtpPolicy::Optional,
            Some(_) => SrtpPolicy::Mandatory,
            None => match self.media_encryption.as_deref().map(str::to_ascii_lowercase) {
                Some(enc) if enc == "sdes" => SrtpPolicy::Mandatory,
                _ => SrtpPolicy::Off,
            },
        }
    }

    /// Registrar URI with an explicit port: TLS defaults to 5061 (RFC 3263),
    /// which rvoip would otherwise not apply to a `sip:` URI.
    pub fn registrar_uri(&self) -> Result<String> {
        let uri = strip_angle(&self.registrar).to_string();
        let (host, port) = uri_host_port(&uri)
            .with_context(|| format!("account '{}': invalid registrar '{uri}'", self.name))?;
        if port.is_some() || self.transport()? != Transport::Tls {
            return Ok(uri);
        }
        let (scheme, rest) = split_scheme(&uri);
        let host_fmt = if host.contains(':') { format!("[{host}]") } else { host.clone() };
        let rest = rest.replacen(&host_fmt, &format!("{host_fmt}:5061"), 1);
        Ok(format!("{scheme}:{rest}"))
    }

    /// Outbound proxy to use, if any. An explicit `outbound_proxy` wins (an
    /// empty string disables it). Otherwise TLS accounts route via the
    /// registrar: gateways such as Telstra's answer with a Contact holding a
    /// bare IP, and rvoip would open a fresh TLS connection to that IP for
    /// BYE/INFO/re-INVITE, failing certificate verification (the cert names
    /// the registrar host). A Route to the registrar keeps in-dialog requests
    /// on the registered connection.
    pub fn outbound_proxy_uri(&self) -> Result<Option<String>> {
        if let Some(proxy) = self.outbound_proxy.as_deref() {
            let proxy = strip_angle(proxy).trim();
            return Ok((!proxy.is_empty()).then(|| proxy.to_string()));
        }
        if self.transport()? != Transport::Tls {
            return Ok(None);
        }
        let uri = self.registrar_uri()?;
        Ok(Some(if uri_param_present(&uri, "lr") { uri } else { format!("{uri};lr") }))
    }

    /// 100rel policy. TLS defaults to `No`: a reliable 18x must be PRACKed
    /// while the dialog is still early, and rvoip sends that PRACK directly
    /// to the 18x Contact. When that Contact is a bare IP (Telstra
    /// BroadWorks), the new TLS connection fails certificate verification,
    /// no PRACK is sent, and the far end withholds its 200 OK: you hear early
    /// media but the call never connects. Without `Supported: 100rel` the
    /// far end sends ordinary 18x responses instead.
    pub fn rel100(&self) -> Result<Rel100> {
        match self.use_100rel.as_deref().map(|v| v.trim().to_ascii_lowercase()) {
            None => Ok(if self.transport()? == Transport::Tls { Rel100::No } else { Rel100::Yes }),
            Some(v) => match v.as_str() {
                "no" | "off" | "false" | "0" | "none" => Ok(Rel100::No),
                "yes" | "on" | "true" | "1" | "supported" => Ok(Rel100::Yes),
                "required" | "require" => Ok(Rel100::Required),
                _ => bail!("account '{}': 100rel must be no, yes or required (got '{v}')", self.name),
            },
        }
    }

    /// User part of the account AOR (`id`).
    pub fn aor_user(&self) -> Result<String> {
        let (_, rest) = split_scheme(&self.id);
        let user = rest
            .split_once('@')
            .map(|(u, _)| u)
            .with_context(|| format!("account '{}': id '{}' has no user part", self.name, self.id))?;
        Ok(user.split(';').next().unwrap_or(user).to_string())
    }

    /// From URI: the AOR, with its host replaced by `from_domain` if given.
    pub fn from_uri(&self) -> Result<String> {
        let id = strip_angle(&self.id);
        let Some(domain) = self.from_domain.as_deref() else {
            return Ok(id.to_string());
        };
        let (scheme, _) = split_scheme(id);
        Ok(format!("{scheme}:{}@{domain}", self.aor_user()?))
    }

    /// Resolve `allow` to RTP payload types, in preference order.
    /// Returns (payload types, warnings). Without `allow` the default is
    /// AMR-WB (both framings), PCMA, PCMU, telephone-event.
    pub fn codecs(&self) -> (Vec<u8>, Vec<String>) {
        let Some(allow) = self.allow.as_ref() else {
            return (DEFAULT_CODECS.to_vec(), Vec::new());
        };
        let names: Vec<String> = match allow {
            OneOrMany::One(s) => s.split([',', ' ']).map(str::to_string).collect(),
            OneOrMany::Many(v) => v.clone(),
        };
        let mut pts = Vec::new();
        let mut warnings = Vec::new();
        for name in names.iter().map(|n| n.trim().to_ascii_lowercase()).filter(|n| !n.is_empty()) {
            let pt = match name.as_str() {
                "ulaw" | "pcmu" | "g711u" => Some(0),
                "alaw" | "pcma" | "g711a" => Some(8),
                "opus" => Some(111),
                // RFC 4867 framings are separate payload types; offer both.
                "amr-wb" | "amrwb" | "amr_wb" | "g722.2" => {
                    pts.extend([AMR_WB_BE, AMR_WB_OA]);
                    None
                }
                "amr-wb-be" => Some(AMR_WB_BE),
                "amr-wb-oa" | "amr-wb-octet" => Some(AMR_WB_OA),
                "telephone-event" | "dtmf" => Some(101),
                "all" => {
                    pts.extend([AMR_WB_BE, AMR_WB_OA, 111, 8, 0]);
                    None
                }
                "g722" => {
                    warnings.push(
                        "g722 is not available: rvoip 0.5.1 has no working G.722 encoder/decoder (use amr-wb or opus for wideband)".into(),
                    );
                    None
                }
                other => {
                    warnings.push(format!("unknown codec '{other}' ignored"));
                    None
                }
            };
            pts.extend(pt);
        }
        let mut seen = std::collections::HashSet::new();
        pts.retain(|pt| seen.insert(*pt));
        if pts.iter().all(|pt| *pt == 101) {
            warnings.push("no usable codecs in 'allow'; using PCMA/PCMU".into());
            pts = vec![8, 0];
        }
        if !pts.contains(&101) {
            pts.push(101);
        }
        (pts, warnings)
    }

    pub fn dtmf_info(&self) -> bool {
        self.dtmf_mode
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("info"))
    }

    pub fn stun_server(&self) -> Option<String> {
        self.stun_srv.as_ref().and_then(|s| s.first()).map(str::to_string)
    }
}

impl Config {
    pub fn default_path() -> Result<PathBuf> {
        let base = match std::env::var_os("XDG_CONFIG_HOME") {
            Some(dir) if !dir.is_empty() => PathBuf::from(dir),
            _ => {
                let home = std::env::var_os("HOME").context("HOME is not set")?;
                PathBuf::from(home).join(".config")
            }
        };
        Ok(base.join("rphone").join("config.toml"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading {}", path.display()))?;
        let config: Config =
            toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
        if config.accounts.is_empty() {
            bail!("{} defines no [[accounts]]", path.display());
        }
        for account in &config.accounts {
            account.transport()?;
            account.aor_user()?;
        }
        Ok(config)
    }
}

fn strip_angle(uri: &str) -> &str {
    let uri = uri.trim();
    uri.strip_prefix('<')
        .and_then(|u| u.strip_suffix('>'))
        .unwrap_or(uri)
}

/// Split `sip:user@host` into (`sip`, `user@host`). Bare values get `sip`.
pub fn split_scheme(uri: &str) -> (&str, &str) {
    let uri = strip_angle(uri);
    match uri.split_once(':') {
        Some((scheme, rest))
            if scheme.eq_ignore_ascii_case("sip") || scheme.eq_ignore_ascii_case("sips") =>
        {
            (scheme, rest)
        }
        _ => ("sip", uri),
    }
}

/// Value of a `;name=value` URI parameter.
pub fn uri_param<'a>(uri: &'a str, name: &str) -> Option<&'a str> {
    strip_angle(uri).split(';').skip(1).find_map(|param| {
        let (k, v) = param.split_once('=')?;
        k.trim().eq_ignore_ascii_case(name).then_some(v.trim())
    })
}

/// Host and optional port of a SIP URI.
fn uri_param_present(uri: &str, name: &str) -> bool {
    strip_angle(uri)
        .split(';')
        .skip(1)
        .any(|p| p.split('=').next().is_some_and(|k| k.trim().eq_ignore_ascii_case(name)))
}

pub fn uri_host_port(uri: &str) -> Option<(String, Option<u16>)> {
    let (_, rest) = split_scheme(uri);
    let hostport = rest.split([';', '?']).next()?;
    let hostport = hostport.rsplit_once('@').map(|(_, h)| h).unwrap_or(hostport);
    if let Some(v6) = hostport.strip_prefix('[') {
        let (host, after) = v6.split_once(']')?;
        let port = after.strip_prefix(':').and_then(|p| p.parse().ok());
        return Some((host.to_string(), port));
    }
    match hostport.rsplit_once(':') {
        Some((host, port)) => Some((host.to_string(), port.parse().ok())),
        None => Some((hostport.to_string(), None)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[[accounts]]
name = "example"
id = "sip:1001@example.com"
registrar = "sip:pbx.example.com;transport=TLS"
realm = "example.com"
username = "authuser"
password = "secret"
local-port = 5071
capture-dev = 2
playback-dev = "alsa_output.pci"
stun-srv= ["stun.example.com", "stun2.example.com"]
method="tlsv1_2"
cipher = "ECDHE-RSA-AES256-GCM-SHA384"
use-srtp = 2
srtp-secure = 0
media_encryption="sdes"
from_domain="example.net"
"#;

    #[test]
    fn parses_pjsua_style_account() {
        let config: Config = toml::from_str(SAMPLE).unwrap();
        let a = &config.accounts[0];
        assert_eq!(a.local_port, Some(5071));
        assert_eq!(a.capture_dev, Some(DeviceSel::Index(2)));
        assert_eq!(a.playback_dev, Some(DeviceSel::Name("alsa_output.pci".into())));
        assert_eq!(a.transport().unwrap(), Transport::Tls);
        assert_eq!(a.srtp(), SrtpPolicy::Mandatory);
        assert_eq!(a.aor_user().unwrap(), "1001");
        assert_eq!(a.from_uri().unwrap(), "sip:1001@example.net");
        assert_eq!(a.stun_server().as_deref(), Some("stun.example.com"));
        assert_eq!(a.registrar_uri().unwrap(), "sip:pbx.example.com:5061;transport=TLS");
        assert_eq!(a.codecs().0, DEFAULT_CODECS);
    }

    #[test]
    fn codec_allow_list() {
        let mut config: Config = toml::from_str(SAMPLE).unwrap();
        let a = &mut config.accounts[0];
        a.allow = Some(OneOrMany::One("alaw, amr-wb, g722".into()));
        let (pts, warnings) = a.codecs();
        assert_eq!(pts, [8, 104, 105, 101]);
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn tls_accounts_route_via_registrar_by_default() {
        let mut config: Config = toml::from_str(SAMPLE).unwrap();
        let a = &mut config.accounts[0];
        assert_eq!(
            a.outbound_proxy_uri().unwrap().as_deref(),
            Some("sip:pbx.example.com:5061;transport=TLS;lr")
        );
        a.outbound_proxy = Some("<sip:sbc.example.com;transport=TLS;lr>".into());
        assert_eq!(a.outbound_proxy_uri().unwrap().as_deref(), Some("sip:sbc.example.com;transport=TLS;lr"));
        a.outbound_proxy = Some(String::new());
        assert_eq!(a.outbound_proxy_uri().unwrap(), None, "empty string opts out");
        a.outbound_proxy = None;
        a.registrar = "sip:pbx.example.com".into();
        a.transport = None;
        if a.transport().unwrap() != Transport::Tls {
            assert_eq!(a.outbound_proxy_uri().unwrap(), None, "UDP: no proxy unless configured");
        }
    }

    #[test]
    fn tls_accounts_disable_100rel_by_default() {
        let mut config: Config = toml::from_str(SAMPLE).unwrap();
        let a = &mut config.accounts[0];
        assert_eq!(a.transport().unwrap(), Transport::Tls);
        assert_eq!(a.rel100().unwrap(), Rel100::No);
        a.use_100rel = Some("required".into());
        assert_eq!(a.rel100().unwrap(), Rel100::Required);
        a.use_100rel = Some("bogus".into());
        assert!(a.rel100().is_err());
        a.use_100rel = None;
        a.transport = Some("udp".into());
        a.registrar = "sip:pbx.example.com".into();
        assert_eq!(a.rel100().unwrap(), Rel100::Yes);
    }

    #[test]
    fn host_port_parsing() {
        assert_eq!(
            uri_host_port("sip:pbx.example.com;transport=TLS"),
            Some(("pbx.example.com".into(), None))
        );
        assert_eq!(
            uri_host_port("sips:1001@10.0.0.1:5061"),
            Some(("10.0.0.1".into(), Some(5061)))
        );
        assert_eq!(uri_host_port("sip:[::1]:5070"), Some(("::1".into(), Some(5070))));
    }
}
