//! SIP controller: owns the rvoip endpoint for the active account, the
//! current call, the audio bridge and the ringer. The UI talks to it over
//! channels with [`Command`]s and receives [`AppEvent`]s back.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use rvoip_sip::{
    Config as SipConfig, Endpoint, EndpointCall, EndpointControl, EndpointEvent, EndpointEvents,
    EndpointIncomingCall, EndpointProfile, EndpointRegistrationStatus, EndpointSipTrace,
    EndpointTransport, RelUsage, SipTraceDirection,
};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use crate::audio::{CallAudio, Reporter, ToneKind, TonePlayer, resolve_device};
use crate::config::{Account, Config, Rel100, SrtpPolicy, Transport, uri_host_port};

#[derive(Debug)]
pub enum Command {
    /// Deregister the current account (if any) and register this one.
    SelectAccount(usize),
    Dial(String),
    Answer,
    /// Hang up the active call, cancel an outgoing one, or reject an incoming one.
    Hangup,
    Dtmf(char),
    ToggleMute,
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegState {
    Unregistered,
    Registering,
    Registered,
    Unregistering,
    Failed,
}

#[derive(Debug, Clone)]
pub enum CallView {
    Idle,
    Outgoing { target: String, status: String },
    Incoming { from: String },
    Active { peer: String, since: Instant },
}

#[derive(Debug, Clone)]
pub struct SipMessage {
    pub timestamp_millis: u64,
    pub outbound: bool,
    pub transport: String,
    pub local: String,
    pub remote: String,
    pub text: String,
}

#[derive(Debug)]
pub enum AppEvent {
    AccountActive(usize),
    Registration(RegState, String),
    Call(CallView),
    Muted(bool),
    /// Media is flowing for the current call; counters for the UI animation.
    Media(Arc<crate::audio::WireStats>),
    /// A DTMF digit was sent successfully.
    DtmfSent(char),
    Sip(SipMessage),
    Log(String),
    Error(String),
    ShutdownComplete,
}

struct Call {
    call: EndpointCall,
    peer: String,
    answered: bool,
}

struct Controller {
    config: Config,
    tx: UnboundedSender<AppEvent>,
    account: Option<usize>,
    control: Option<EndpointControl>,
    events: Option<EndpointEvents>,
    call: Option<Call>,
    incoming: Option<EndpointIncomingCall>,
    audio: Option<CallAudio>,
    tone: Option<TonePlayer>,
    muted: Arc<AtomicBool>,
    devices: Devices,
}

#[derive(Default, Clone)]
struct Devices {
    capture: Option<String>,
    playback: Option<String>,
    ring: Option<String>,
}

pub async fn run(config: Config, mut rx: UnboundedReceiver<Command>, tx: UnboundedSender<AppEvent>) {
    let mut c = Controller {
        config,
        tx,
        account: None,
        control: None,
        events: None,
        call: None,
        incoming: None,
        audio: None,
        tone: None,
        muted: Arc::new(AtomicBool::new(false)),
        devices: Devices::default(),
    };
    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                None | Some(Command::Shutdown) => break,
                Some(cmd) => c.command(cmd).await,
            },
            ev = next_event(&mut c.events) => match ev {
                Ok(Some(ev)) => c.endpoint_event(ev).await,
                Ok(None) => {
                    c.events = None;
                    c.error("SIP event stream closed".into());
                }
                Err(e) => c.error(format!("SIP event error: {e}")),
            },
        }
    }
    c.teardown().await;
    c.send(AppEvent::ShutdownComplete);
}

/// How long to wait for each call to finish hanging up during teardown.
const HANGUP_WAIT: Duration = Duration::from_secs(5);
/// How long to wait for the registrar to confirm the un-REGISTER.
const UNREGISTER_WAIT: Duration = Duration::from_secs(4);

async fn next_event(events: &mut Option<EndpointEvents>) -> rvoip_sip::Result<Option<EndpointEvent>> {
    match events {
        Some(events) => events.next().await,
        None => std::future::pending().await,
    }
}

impl Controller {
    fn send(&self, ev: AppEvent) {
        let _ = self.tx.send(ev);
    }
    fn log(&self, msg: String) {
        self.send(AppEvent::Log(msg));
    }
    fn error(&self, msg: String) {
        self.send(AppEvent::Error(msg));
    }
    fn reporter(&self) -> Reporter {
        let tx = self.tx.clone();
        Arc::new(move |msg| {
            let _ = tx.send(AppEvent::Error(msg));
        })
    }
    fn account_cfg(&self) -> Option<&Account> {
        self.account.and_then(|i| self.config.accounts.get(i))
    }

    async fn command(&mut self, cmd: Command) {
        match cmd {
            Command::SelectAccount(idx) => self.select_account(idx).await,
            Command::Dial(target) => self.dial(target).await,
            Command::Answer => self.answer().await,
            Command::Hangup => self.hangup().await,
            Command::Dtmf(digit) => self.dtmf(digit).await,
            Command::ToggleMute => {
                let muted = !self.muted.load(Ordering::Relaxed);
                self.muted.store(muted, Ordering::Relaxed);
                self.send(AppEvent::Muted(muted));
            }
            Command::Shutdown => {}
        }
    }

    // ----- accounts -------------------------------------------------------

    async fn select_account(&mut self, idx: usize) {
        let Some(account) = self.config.accounts.get(idx).cloned() else {
            return self.error(format!("no account #{idx}"));
        };
        self.teardown().await;
        self.account = Some(idx);
        self.send(AppEvent::AccountActive(idx));
        self.send(AppEvent::Registration(RegState::Registering, format!("starting {}", account.name)));
        if account.outbound_proxy.is_none()
            && let Ok(Some(proxy)) = account.outbound_proxy_uri()
        {
            self.log(format!("TLS: routing via registrar {proxy} (set outbound_proxy = \"\" to disable)"));
        }

        self.devices = Devices {
            capture: self.device(account.capture_dev.as_ref(), false, "capture-dev"),
            playback: self.device(account.playback_dev.as_ref(), true, "playback-dev"),
            ring: None,
        };
        self.devices.ring = match self.config.general.ring_dev.clone() {
            Some(sel) => self.device(Some(&sel), true, "ring-dev"),
            None => self.devices.playback.clone(),
        };
        for (key, set) in [("method", account.method.is_some()), ("cipher", account.cipher.is_some())] {
            if set {
                self.log(format!("{}: '{key}' is not configurable in rvoip; using its TLS defaults", account.name));
            }
        }

        for w in account.codecs().1 {
            self.error(format!("{}: {w}", account.name));
        }

        let endpoint = match build_endpoint(&account, &self.config).await {
            Ok(ep) => ep,
            Err(e) => {
                self.send(AppEvent::Registration(RegState::Failed, format!("{e:#}")));
                return;
            }
        };
        let (control, events) = endpoint.split();
        self.events = Some(events);
        // Keep handling endpoint events (SIP trace, registration state) while
        // the REGISTER transaction runs, so the UI sees retransmissions live.
        let result = {
            let register = control.register();
            tokio::pin!(register);
            loop {
                tokio::select! {
                    r = &mut register => break r,
                    ev = next_event(&mut self.events) => match ev {
                        Ok(Some(ev)) => self.endpoint_event(ev).await,
                        Ok(None) => self.events = None,
                        Err(e) => self.error(format!("SIP event error: {e}")),
                    },
                }
            }
        };
        match result {
            Ok(()) => self.send(AppEvent::Registration(
                RegState::Registering,
                format!("registering with {}", account.registrar),
            )),
            Err(e) => self.send(AppEvent::Registration(RegState::Failed, format!("register: {e}"))),
        }
        self.control = Some(control);
    }

    fn device(&self, sel: Option<&crate::config::DeviceSel>, playback: bool, key: &str) -> Option<String> {
        match resolve_device(sel, playback) {
            Ok(dev) => dev,
            Err(e) => {
                self.error(format!("{key}: {e:#}; using default device"));
                None
            }
        }
    }

    /// Drop calls, deregister and shut down the current endpoint.
    /// Hang up every call, then deregister and shut the endpoint down.
    /// Used on exit and when switching accounts.
    async fn teardown(&mut self) {
        self.stop_media();
        if self.incoming.is_some() || self.call.is_some() {
            self.hangup_all().await;
        }
        if let Some(control) = self.control.take() {
            let name = self.account_cfg().map(|a| a.name.clone()).unwrap_or_default();
            self.send(AppEvent::Registration(RegState::Unregistering, format!("deregistering {name}")));
            if let Err(e) = self.pump(control.unregister_and_wait(Some(UNREGISTER_WAIT))).await {
                self.log(format!("deregister: {e}"));
            }
            if let Err(e) = control.shutdown().await {
                self.log(format!("endpoint shutdown: {e}"));
            }
            self.send(AppEvent::Registration(RegState::Unregistered, format!("{name} deregistered")));
        }
        self.events = None;
        self.send(AppEvent::Call(CallView::Idle));
    }

    /// End the ringing incoming call and the current call, waiting for each
    /// to finish (BYE answered / CANCEL completed) before returning.
    async fn hangup_all(&mut self) {
        if let Some(incoming) = self.incoming.take() {
            let from = incoming.from().to_string();
            match self.pump(incoming.decline()).await {
                Ok(()) => self.log(format!("rejected call from {from} before deregistering")),
                Err(e) => self.error(format!("reject {from}: {e}")),
            }
        }
        if let Some(call) = self.call.take() {
            self.log(format!("hanging up {} before deregistering", call.peer));
            match self.pump(call.call.hangup_and_wait(Some(HANGUP_WAIT))).await {
                Ok(reason) => self.log(format!("call with {} ended: {reason}", call.peer)),
                Err(e) => self.error(format!("hangup {}: {e}", call.peer)),
            }
        }
        self.send(AppEvent::Call(CallView::Idle));
    }

    /// Await `fut` while still servicing endpoint events: SIP traces reach
    /// the UI, and any call that arrives meanwhile is turned away so nothing
    /// is left up when we deregister.
    async fn pump<T>(&mut self, fut: impl std::future::Future<Output = T>) -> T {
        tokio::pin!(fut);
        let result = loop {
            tokio::select! {
                r = &mut fut => break r,
                ev = next_event(&mut self.events) => match ev {
                    Ok(Some(ev)) => self.teardown_event(ev).await,
                    _ => self.events = None,
                },
            }
        };
        while let Some(ev) = self.events.as_mut().and_then(|e| e.try_next()) {
            self.teardown_event(ev).await;
        }
        result
    }

    async fn teardown_event(&mut self, ev: EndpointEvent) {
        match ev {
            EndpointEvent::SipTrace(t) => self.send(AppEvent::Sip(trace(t))),
            EndpointEvent::IncomingCall(incoming) => {
                let from = incoming.from().to_string();
                let _ = incoming.reject(480, "Temporarily Unavailable").await;
                self.log(format!("rejected call from {from}: shutting down"));
            }
            _ => {}
        }
    }

    // ----- calls ----------------------------------------------------------

    fn stop_media(&mut self) {
        self.tone = None;
        self.audio = None;
    }

    /// Open a recording for a call with `peer` if `record-calls` is on.
    fn recorder(&self, peer: &str) -> Option<crate::recorder::Recorder> {
        if !self.config.general.record_calls {
            return None;
        }
        let account = self.account_cfg().map(|a| a.name.clone()).unwrap_or_default();
        let path = match crate::recorder::recordings_dir() {
            Ok(dir) => dir.join(crate::recorder::file_name(chrono::Utc::now(), peer, &account)),
            Err(e) => {
                self.error(format!("recording: {e:#}"));
                return None;
            }
        };
        match crate::recorder::Recorder::start(&path, self.reporter()) {
            Ok(r) => {
                self.log(format!("recording to {}", path.display()));
                Some(r)
            }
            Err(e) => {
                self.error(format!("recording: {e:#}"));
                None
            }
        }
    }

    async fn start_audio(&mut self, call: &EndpointCall, peer: &str) {
        if self.audio.is_some() {
            return;
        }
        match CallAudio::start(
            call,
            self.devices.capture.clone(),
            self.devices.playback.clone(),
            self.muted.clone(),
            self.recorder(peer),
            self.reporter(),
        )
        .await
        {
            Ok(audio) => {
                self.send(AppEvent::Media(audio.stats.clone()));
                self.audio = Some(audio);
                match call.as_session_handle().negotiated_media().await {
                    Ok(Some(m)) => self.log(format!(
                        "codec: {}/{}{} (PT {}){}",
                        m.codec,
                        m.clock_rate,
                        if m.channels > 1 { format!("/{}", m.channels) } else { String::new() },
                        m.payload_type,
                        m.fmtp.map(|f| format!(" {f}")).unwrap_or_default()
                    )),
                    Ok(None) => self.log("codec: not negotiated yet".into()),
                    Err(e) => self.log(format!("codec: unknown ({e})")),
                }
            }
            Err(e) => self.error(format!("audio: {e}")),
        }
    }

    async fn dial(&mut self, target: String) {
        let target = target.trim().to_string();
        if target.is_empty() {
            return;
        }
        if self.call.is_some() || self.incoming.is_some() {
            return self.log("already in a call".into());
        }
        let Some(control) = self.control.as_ref() else {
            return self.error("no account is active".into());
        };
        let builder = match control.invite(&target) {
            Ok(b) => b,
            Err(e) => return self.error(format!("dial {target}: {e}")),
        };
        match builder.send().await {
            Ok(id) => {
                let call = control.wrap_call(id);
                self.muted.store(false, Ordering::Relaxed);
                self.send(AppEvent::Muted(false));
                self.call = Some(Call { call, peer: target.clone(), answered: false });
                self.send(AppEvent::Call(CallView::Outgoing { target, status: "calling".into() }));
            }
            Err(e) => self.error(format!("dial {target}: {e}")),
        }
    }

    async fn answer(&mut self) {
        let Some(incoming) = self.incoming.take() else { return };
        self.tone = None;
        let from = incoming.from().to_string();
        match incoming.answer().await {
            Ok(call) => {
                self.muted.store(false, Ordering::Relaxed);
                self.send(AppEvent::Muted(false));
                self.start_audio(&call, &from).await;
                self.call = Some(Call { call, peer: from.clone(), answered: true });
                self.send(AppEvent::Call(CallView::Active { peer: from, since: Instant::now() }));
            }
            Err(e) => {
                self.error(format!("answer: {e}"));
                self.send(AppEvent::Call(CallView::Idle));
            }
        }
    }

    async fn hangup(&mut self) {
        if let Some(incoming) = self.incoming.take() {
            self.stop_media();
            let from = incoming.from().to_string();
            match incoming.decline().await {
                Ok(()) => self.log(format!("rejected call from {from}")),
                Err(e) => self.error(format!("reject: {e}")),
            }
            self.send(AppEvent::Call(CallView::Idle));
        } else if let Some(call) = self.call.take() {
            self.stop_media();
            if let Err(e) = call.call.hangup().await {
                self.error(format!("hangup: {e}"));
            }
            self.log(format!("hung up {}", call.peer));
            self.send(AppEvent::Call(CallView::Idle));
        }
    }

    async fn dtmf(&mut self, digit: char) {
        let Some(call) = self.call.as_ref().filter(|c| c.answered) else { return };
        let result = if self.account_cfg().is_some_and(Account::dtmf_info) {
            call.call
                .as_session_handle()
                .info("application/dtmf-relay")
                .with_body(format!("Signal={digit}\r\nDuration=160\r\n"))
                .send()
                .await
        } else {
            call.call.send_dtmf(digit).await
        };
        match result {
            Ok(_) => self.send(AppEvent::DtmfSent(digit)),
            Err(e) => self.error(format!("DTMF {digit}: {e}")),
        }
    }

    // ----- endpoint events -------------------------------------------------

    fn is_current(&self, id: &rvoip_sip::EndpointCallId) -> bool {
        self.call.as_ref().is_some_and(|c| c.call.id() == *id)
    }

    async fn endpoint_event(&mut self, ev: EndpointEvent) {
        match ev {
            EndpointEvent::SipTrace(t) => self.send(AppEvent::Sip(trace(t))),
            EndpointEvent::RegistrationChanged(info) => {
                let (state, text) = match info.status {
                    EndpointRegistrationStatus::Registered => (
                        RegState::Registered,
                        format!(
                            "registered{}",
                            info.accepted_expires_secs
                                .or(info.expires_secs)
                                .map(|s| format!(" ({s}s)"))
                                .unwrap_or_default()
                        ),
                    ),
                    EndpointRegistrationStatus::Registering => (RegState::Registering, "registering".into()),
                    EndpointRegistrationStatus::Unregistering => (RegState::Unregistering, "deregistering".into()),
                    EndpointRegistrationStatus::Unregistered => (RegState::Unregistered, "not registered".into()),
                    EndpointRegistrationStatus::Failed => (
                        RegState::Failed,
                        format!("failed: {}", info.last_failure.as_deref().unwrap_or("unknown error")),
                    ),
                };
                self.send(AppEvent::Registration(state, text));
            }
            EndpointEvent::IncomingCall(incoming) => {
                let from = incoming.from().to_string();
                if self.call.is_some() || self.incoming.is_some() {
                    let _ = incoming.busy().await;
                    self.log(format!("busy: rejected call from {from}"));
                    return;
                }
                self.log(format!("incoming call from {from}"));
                self.tone = Some(TonePlayer::start(ToneKind::Ring, self.devices.ring.clone(), self.reporter()));
                self.incoming = Some(incoming);
                self.send(AppEvent::Call(CallView::Incoming { from }));
            }
            EndpointEvent::CallCancelled { call_id } => {
                if self.incoming.as_ref().is_some_and(|i| i.id() == call_id) {
                    let from = self.incoming.take().map(|i| i.from().to_string()).unwrap_or_default();
                    self.stop_media();
                    self.log(format!("missed call from {from}"));
                    self.send(AppEvent::Call(CallView::Idle));
                }
            }
            EndpointEvent::CallProgress { call_id, status_code, reason, has_sdp } => {
                if !self.is_current(&call_id) {
                    return;
                }
                let (call, peer) = self.call.as_ref().map(|c| (c.call.clone(), c.peer.clone())).expect("current call");
                if has_sdp {
                    // Early media (e.g. 183 Session Progress): play the far end's tones.
                    self.tone = None;
                    self.start_audio(&call, &peer).await;
                } else if status_code == 180 && self.audio.is_none() && self.tone.is_none() {
                    self.tone = Some(TonePlayer::start(ToneKind::Ringback, self.devices.playback.clone(), self.reporter()));
                }
                let target = self.call.as_ref().map(|c| c.peer.clone()).unwrap_or_default();
                self.send(AppEvent::Call(CallView::Outgoing {
                    target,
                    status: format!("{status_code} {reason}"),
                }));
            }
            EndpointEvent::CallAnswered { call, .. } => {
                if !self.is_current(&call.id()) {
                    return;
                }
                self.tone = None;
                let peer = self.call.as_ref().map(|c| c.peer.clone()).unwrap_or_default();
                self.start_audio(&call, &peer).await;
                let peer = match self.call.as_mut() {
                    Some(c) => {
                        c.answered = true;
                        c.call = call;
                        c.peer.clone()
                    }
                    None => return,
                };
                self.send(AppEvent::Call(CallView::Active { peer, since: Instant::now() }));
            }
            EndpointEvent::CallEnded { call_id, reason } => {
                if self.is_current(&call_id) {
                    self.call = None;
                    self.stop_media();
                    self.log(format!("call ended: {reason}"));
                    self.send(AppEvent::Call(CallView::Idle));
                }
            }
            EndpointEvent::CallFailed { call_id, status_code, reason } => {
                if self.is_current(&call_id) {
                    self.call = None;
                    self.stop_media();
                    self.error(format!("call failed: {status_code} {reason}"));
                    self.send(AppEvent::Call(CallView::Idle));
                }
            }
            EndpointEvent::DtmfReceived { digit, .. } => self.log(format!("received DTMF {digit}")),
            EndpointEvent::RemoteHold { .. } => self.log("remote party put the call on hold".into()),
            EndpointEvent::RemoteResume { .. } => self.log("remote party resumed the call".into()),
            EndpointEvent::LocalHold { .. } | EndpointEvent::LocalResume { .. } => {}
            EndpointEvent::NetworkError { error, .. } => self.error(format!("network: {error}")),
            EndpointEvent::Info { message, .. } => self.log(message),
        }
    }
}

fn trace(t: EndpointSipTrace) -> SipMessage {
    SipMessage {
        timestamp_millis: t.timestamp_unix_millis,
        outbound: t.direction == SipTraceDirection::Outbound,
        transport: t.transport,
        local: t.local_addr,
        remote: t.remote_addr,
        text: t.raw_message,
    }
}

/// Pick the local interface address used to reach `host` (no packets are sent).
async fn local_ip_towards(host: &str, port: u16) -> IpAddr {
    let target = tokio::net::lookup_host((host, port)).await.ok().and_then(|mut a| a.find(|a| a.is_ipv4()));
    let probe = |dest: std::net::SocketAddr| -> Option<IpAddr> {
        let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
        sock.connect(dest).ok()?;
        Some(sock.local_addr().ok()?.ip())
    };
    target
        .and_then(probe)
        .or_else(|| probe("8.8.8.8:53".parse().unwrap()))
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST))
}

async fn build_endpoint(account: &Account, config: &Config) -> Result<Endpoint> {
    let transport = account.transport()?;
    let (host, port) = uri_host_port(&account.registrar)
        .with_context(|| format!("invalid registrar '{}'", account.registrar))?;
    let default_port = if transport == Transport::Tls { 5061 } else { 5060 };
    let local_ip = local_ip_towards(&host, port.unwrap_or(default_port)).await;
    let local_port = account.local_port.unwrap_or(5060);
    let user = account.aor_user()?;

    let mut sip = SipConfig::on(&user, local_ip, local_port);
    if transport == Transport::Tls {
        sip = sip.tls_registered_flow_symmetric(format!("urn:uuid:{}", uuid::Uuid::new_v4()));
    }
    match account.srtp() {
        SrtpPolicy::Off => {
            sip.offer_srtp = false;
            sip.srtp_required = false;
        }
        SrtpPolicy::Optional => {
            sip.offer_srtp = true;
            sip.srtp_required = false;
        }
        SrtpPolicy::Mandatory => {
            sip.offer_srtp = true;
            sip.srtp_required = true;
        }
    }
    sip.offered_codecs = account.codecs().0;
    sip.use_100rel = match account.rel100()? {
        Rel100::No => RelUsage::NotSupported,
        Rel100::Yes => RelUsage::Supported,
        Rel100::Required => RelUsage::Required,
    };
    if let Some(stun) = account.stun_server() {
        sip.stun_server = Some(stun);
    }
    if let Some(ca) = account.tls_ca_file.clone() {
        sip.tls_extra_ca_path = Some(ca);
    }
    let redact = config.general.redact_sip_trace;
    if !redact {
        sip = sip.trace_passthrough_for_development();
    }
    sip.sip_trace.enabled = true;
    sip.sip_trace.include_body = true;
    sip.sip_trace.redact_sensitive_headers = redact;
    sip.sip_trace.capacity = config.general.sip_trace_capacity.max(1);

    // Endpoint-level transport stays UDP so URIs are used exactly as
    // configured (e.g. `sip:host;transport=TLS` is not rewritten to `sips:`);
    // the `;transport=` parameter selects TLS/TCP on the wire.
    let mut builder = Endpoint::builder()
        .name(&user)
        .profile(EndpointProfile::Custom(sip))
        .transport(EndpointTransport::Udp)
        .account(&user)
        .auth_username(&account.username)
        .password(&account.password)
        .registrar(account.registrar_uri()?)
        .from_uri(account.from_uri()?);
    if let Some(expires) = account.expires {
        builder = builder.expires(expires);
    }
    if let Some(proxy) = account.outbound_proxy_uri()? {
        builder = builder.outbound_proxy(proxy);
    }
    builder.build().await.context("starting SIP endpoint")
}
