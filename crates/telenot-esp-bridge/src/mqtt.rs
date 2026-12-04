//! Slice 6: MQTT client (`esp-mqtt`) — implements `telenot_app::MqttSink` and mirrors the
//! host daemon (`telenot-sim` `HostSink`), but with `EspMqttClient` instead of `rumqttc`.
//!
//! - `publish`/`publish_raw`: retained/live publishes (outbox = `enqueue`, never blocks the
//!   poll loop).
//! - LWT `availability=offline` (retained) on unplanned disconnect.
//! - Command topic subscribed → incoming commands enqueued ONLY as `Intent::Command` (never
//!   directly into the core); disarm stays fail-closed (PIN + remote disarm checked in loop).
//! - `test_connection`: one-shot probe in a worker thread (never in the serial owner).

use std::net::{TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use esp_idf_svc::mqtt::client::{
    Details, EspMqttClient, EventPayload, LwtConfiguration, MqttClientConfiguration, QoS,
};
use esp_idf_svc::sys::EspError;
use esp_idf_svc::tls::X509;
use telenot_app::app::PendingCert;
use telenot_app::mqtt::{MqttSink, MqttTarget, MqttTestResult};
use telenot_app::{App, Intent};

/// Reuse at most two static certificates required by the SDK; bounded to 16 KiB.
fn cached_pem_nul(pem: &str) -> Result<&'static [u8], EspError> {
    // The SDK requires static certificates. Bound retention and reuse identical certificates.
    static CACHE: Mutex<Vec<&'static [u8]>> = Mutex::new(Vec::new());
    let mut cache = CACHE.lock().unwrap();
    if let Some(&bytes) = cache
        .iter()
        .find(|b| b.strip_suffix(&[0]).unwrap_or(b) == pem.as_bytes())
    {
        return Ok(bytes);
    }
    if pem.len() > 8192 || cache.len() >= 2 {
        log::error!("Zertifikat-Cache voll/zu gross: vor weiterem Zertifikatswechsel neu starten");
        return Err(EspError::from_infallible::<
            { esp_idf_svc::sys::ESP_ERR_NO_MEM },
        >());
    }
    let mut bytes = pem.as_bytes().to_vec();
    if !bytes.ends_with(&[0]) {
        bytes.push(0);
    }
    let bytes = Box::leak(bytes.into_boxed_slice());
    cache.push(bytes);
    Ok(bytes)
}

/// Broker URI from host/port/TLS (`mqtt://` or `mqtts://`).
fn broker_url(host: &str, port: u16, tls: bool) -> String {
    let scheme = if tls { "mqtts" } else { "mqtt" };
    format!("{scheme}://{host}:{port}")
}

/// TLS configuration for `MqttClientConfiguration`:
/// - **pinned cert** → verify against exactly this cert (self-signed + MITM-resistant).
/// - otherwise → public CA bundle (`esp_crt_bundle_attach`).
///
/// There is deliberately no "skip verification" mode: esp-mqtt has no opt-out for chain
/// verification (`skip_cert_common_name_check` only skips the hostname check), so an
/// insecure mode could never connect anyway — self-signed brokers go through TOFU pinning.
fn tls_conf(conf: &mut MqttClientConfiguration, tls: bool, pinned: Option<&'static [u8]>) {
    if !tls {
        return;
    }
    if let Some(pem_nul) = pinned {
        conf.server_certificate = Some(X509::pem_until_nul(pem_nul));
        conf.skip_cert_common_name_check = true; // self-signed CN rarely matches the host
    } else {
        conf.crt_bundle_attach = Some(esp_idf_svc::sys::esp_crt_bundle_attach);
    }
}

/// Poll-loop MQTT sink. `client == None` = log-only (MQTT not configured).
pub struct EspMqttSink {
    root: String,
    connected: Arc<AtomicBool>,
    connections: Arc<AtomicU32>,
    pub publish_errors: u32,
    /// One deletion in flight; the owner holds the persistent compact journal.
    deletion_ack: Arc<Mutex<Option<(u32, bool)>>>,
    setup: telenot_app::mqtt::PublishBatch,
    retry: bool,
    last_retry: u64,
    client: Option<EspMqttClient<'static>>,
    /// Set by the event pump on every Connect. Drained by [`Self::poll_resubscribe`] on the
    /// POLL-LOOP thread — subscribing from the `conn.next()` pump thread deadlocks the
    /// esp-idf-svc client, so the pump only signals and the loop does the subscribe.
    resub: Arc<AtomicBool>,
    /// Retained wipe sent, subscribe pending (phase 2 of [`Self::poll_resubscribe`]).
    resub_wiped: bool,
    cmd_topic: String,
    area_cmd_topic: String,
}

impl EspMqttSink {
    /// Log-only sink (no broker) — while MQTT is not configured.
    pub fn disconnected(root: String) -> Self {
        Self {
            root,
            connected: Arc::new(AtomicBool::new(false)),
            connections: Arc::new(AtomicU32::new(0)),
            publish_errors: 0,
            deletion_ack: Arc::new(Mutex::new(None)),
            setup: telenot_app::mqtt::PublishBatch::default(),
            retry: false,
            last_retry: 0,
            client: None,
            resub: Arc::new(AtomicBool::new(false)),
            resub_wiped: false,
            cmd_topic: String::new(),
            area_cmd_topic: String::new(),
        }
    }

    /// (Re)subscribes the command topics after a (re)connect. MUST be called from the poll loop
    /// (owner of the client), NEVER from the `conn.next()` event pump — the pump only sets the
    /// flag. This is the fix for the deadlock/"HA commands never reached the bridge" bug.
    ///
    /// Two phases per (re)connect: **first** wipe any retained message off the command
    /// topics (empty retained publish), **then** — one poll iteration later — subscribe.
    /// The broker replays retained publishes on every new subscription, and the ESP event
    /// API does not expose the incoming retain flag — so a retained arm/disarm stored at
    /// the broker would execute on every reconnect (MQTT-CONTRACT: retain=false is
    /// mandatory). Wiping before subscribing enforces the contract broker-side; the poll
    /// gap gives the QoS1 wipes time to land before the SUBSCRIBE.
    pub fn poll_resubscribe(&mut self) -> bool {
        if self.resub.swap(false, Ordering::SeqCst) {
            if let Some(c) = self.client.as_mut() {
                let _ = c.enqueue(&self.cmd_topic, QoS::AtLeastOnce, true, &[]);
                for id in 1..=telenot_config::AREA_ID_MAX {
                    let topic = format!("{}/area/{id}/command", self.root);
                    let _ = c.enqueue(&topic, QoS::AtLeastOnce, true, &[]);
                }
                log::info!("MQTT: retained Commands geleert (vor Subscribe)");
            }
            self.resub_wiped = true;
            return false;
        }
        if self.resub_wiped {
            self.resub_wiped = false;
            if let Some(c) = self.client.as_mut() {
                let _ = c.subscribe(&self.cmd_topic, QoS::AtLeastOnce);
                let _ = c.subscribe(&self.area_cmd_topic, QoS::AtLeastOnce);
                log::info!(
                    "MQTT subscribed: {}, {}",
                    self.cmd_topic,
                    self.area_cmd_topic
                );
            }
            return true;
        }
        false
    }

    pub fn reconnects(&self) -> u32 {
        self.connections.load(Ordering::Relaxed).saturating_sub(1)
    }
    pub fn retry_due(&mut self, now: u64) -> bool {
        if self.retry && self.is_connected() && now.saturating_sub(self.last_retry) >= 30_000 {
            self.retry = false;
            self.last_retry = now;
            true
        } else {
            false
        }
    }

    /// Connects to the broker: LWT `availability=offline` retained, command topic subscribed,
    /// event pump in its own thread (keeps the client alive + forwards commands as intents).
    /// `app` is shared ONLY for incoming commands.
    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        root: String,
        host: &str,
        port: u16,
        tls: bool,
        username: &str,
        password: Option<&str>,
        pinned_cert: Option<&str>,
        app: Arc<Mutex<App>>,
    ) -> Result<Self, EspError> {
        let url = broker_url(host, port, tls);
        let lwt_topic = format!("{root}/availability");
        let cmd_topic = format!("{root}/command");
        let user = (!username.is_empty()).then_some(username);
        let pinned = pinned_cert.map(cached_pem_nul).transpose()?;

        let mut conf = MqttClientConfiguration {
            client_id: Some("telenot-esp-bridge"),
            outbox_limit: Some(32 * 1024),
            keep_alive_interval: Some(Duration::from_secs(15)),
            lwt: Some(LwtConfiguration {
                topic: &lwt_topic,
                payload: b"offline",
                qos: QoS::AtLeastOnce,
                retain: true,
            }),
            username: user,
            password: password.filter(|_| user.is_some()),
            ..Default::default()
        };
        tls_conf(&mut conf, tls, pinned);

        let (client, mut conn) = EspMqttClient::new(&url, &conf)?;
        // esp-mqtt connects ASYNCHRONOUSLY. Two traps: (1) subscribing right after `new()` races
        // the connect and fails silently (publish is unaffected — `enqueue` buffers); (2)
        // subscribing from THIS pump thread (the one draining `conn.next()`) DEADLOCKS the
        // esp-idf-svc client. So the pump only raises a flag on Connect; the poll loop does the
        // actual subscribe via `poll_resubscribe` (it owns the client).
        let resub = Arc::new(AtomicBool::new(false));
        let resub_pump = Arc::clone(&resub);
        let connected = Arc::new(AtomicBool::new(false));
        let connected_pump = Arc::clone(&connected);
        let connections = Arc::new(AtomicU32::new(0));
        let connections_pump = Arc::clone(&connections);
        let deletion_ack = Arc::new(Mutex::new(None::<(u32, bool)>));
        let deletion_ack_pump = deletion_ack.clone();

        // Event pump: MUST run, otherwise the client blocks. Signals (re)subscribe on Connect +
        // forwards command publishes as intents (the loop authorises fail-closed).
        let cmd_for_thread = cmd_topic.clone();
        // Multi-area panels (hiplex): {root}/area/{id}/command routes arm commands to the
        // given Sicherungsbereich; same payload contract and authorization as {root}/command.
        let area_prefix = format!("{root}/area/");
        let pump = std::thread::Builder::new()
            .name("mqtt-ev".into())
            // 8 KB instead of 6: TLS handshake callbacks run in this task — 6 KB was marginal
            // (a silent stack overflow would reboot without a useful log). Deliberately paying
            // 2 KB of heap for stability.
            .stack_size(8 * 1024)
            .spawn(move || {
                while let Ok(event) = conn.next() {
                    match event.payload() {
                        // Signal (re)subscribe on every (re)connect — never touch the client here.
                        EventPayload::Connected(_) => {
                            connected_pump.store(true, Ordering::SeqCst);
                            connections_pump.fetch_add(1, Ordering::Relaxed);
                            resub_pump.store(true, Ordering::SeqCst);
                        }
                        EventPayload::Disconnected | EventPayload::Error(_) => {
                            connected_pump.store(false, Ordering::SeqCst)
                        }
                        EventPayload::Deleted(id) => {
                            let mut ack = deletion_ack_pump.lock().unwrap();
                            if ack.is_some_and(|(expected, _)| expected == id) {
                                *ack = None;
                            }
                        }
                        EventPayload::Published(id) => {
                            let mut ack = deletion_ack_pump.lock().unwrap();
                            if let Some((expected, done)) = ack.as_mut() {
                                if *expected == id {
                                    *done = true;
                                }
                            }
                        }
                        EventPayload::Received {
                            topic: Some(t),
                            data,
                            details,
                            ..
                        } => {
                            // Only complete messages are commands: a payload beyond the MQTT
                            // buffer arrives chunked (InitialChunk carries the topic,
                            // SubsequentChunk none) and must never be parsed as if complete.
                            // No reassembly — real commands are tiny (COMMAND_PAYLOAD_MAX).
                            if !matches!(details, Details::Complete) {
                                log::warn!("MQTT: fragmentierte Nachricht auf {t} verworfen");
                                continue;
                            }
                            // {root}/command → area None; {root}/area/{id}/command → Some(id).
                            let area = if t == cmd_for_thread {
                                Some(None)
                            } else {
                                t.strip_prefix(&area_prefix)
                                    .and_then(|rest| rest.strip_suffix("/command"))
                                    .and_then(|id| id.parse::<u8>().ok())
                                    .map(Some)
                            };
                            if let Some(area) = area {
                                if data.is_empty() {
                                    // Our own retained wipes (empty payload) may echo back
                                    // if a wipe lands after the subscribe — never a command.
                                    continue;
                                }
                                // The ESP event API does not expose the retain flag; retained
                                // commands are prevented broker-side instead (wipe before
                                // subscribe, see `poll_resubscribe`). Disarm additionally
                                // stays fail-closed via PIN + remote-disarm gate.
                                let panel_kind = app.lock().unwrap().persisted.panel.kind;
                                match telenot_app::parse_command_message(data, false, panel_kind) {
                                    Ok((cmd, pin)) => {
                                        // Route arm commands from an area topic to that area;
                                        // bypass/output are area-agnostic and pass unchanged.
                                        let cmd = match (cmd, area) {
                                            (telenot_app::BridgeCommand::Arm(a), Some(id))
                                                if id != 1 =>
                                            {
                                                telenot_app::BridgeCommand::ArmArea {
                                                    cmd: a,
                                                    area: id,
                                                }
                                            }
                                            (c, _) => c,
                                        };
                                        app.lock()
                                            .unwrap()
                                            .intents
                                            .push(Intent::Command { cmd, pin })
                                    }
                                    Err(reason) => log::warn!("MQTT-Command verworfen: {reason}"),
                                }
                            }
                        }
                        _ => {}
                    }
                }
                connected_pump.store(false, Ordering::SeqCst);
                log::info!("MQTT-Event-Pump beendet");
            });

        if pump.is_err() {
            return Err(EspError::from_infallible::<
                { esp_idf_svc::sys::ESP_ERR_NO_MEM },
            >());
        }
        let area_cmd_topic = format!("{root}/area/+/command");
        log::info!("MQTT-Client gestartet: {url}");
        Ok(Self {
            root,
            connected,
            connections,
            publish_errors: 0,
            deletion_ack,
            setup: telenot_app::mqtt::PublishBatch::default(),
            retry: false,
            last_retry: 0,
            client: Some(client),
            resub,
            resub_wiped: false,
            cmd_topic,
            area_cmd_topic,
        })
    }

    pub fn request_setup(&mut self) {
        self.setup.restart();
    }
    /// Track one QoS1 clear until the broker acknowledges its exact message ID.
    pub fn deletion_in_flight(&self) -> bool {
        self.deletion_ack.lock().unwrap().is_some()
    }
    pub fn deletion_delivered(&self) -> bool {
        self.deletion_ack
            .lock()
            .unwrap()
            .is_some_and(|(_, done)| done)
    }
    pub fn reset_deletion(&mut self) {
        *self.deletion_ack.lock().unwrap() = None;
    }
    pub fn send_deletion(&mut self, topic: &str) {
        if !self.is_connected() {
            return;
        }
        let mut ack = self.deletion_ack.lock().unwrap();
        // Expired outbox entries may have no Deleted event in SDK configurations.
        // Retrying an unacknowledged empty retained publish is idempotent.
        if ack.is_some_and(|(_, done)| !done)
            && self
                .client
                .as_ref()
                .is_some_and(|c| c.get_outbox_size() == 0)
        {
            *ack = None;
        }
        if ack.is_none() {
            if let Some(client) = self.client.as_mut() {
                if let Ok(id) = client.enqueue(topic, QoS::AtLeastOnce, true, b"") {
                    *ack = Some((id, false));
                }
            }
        }
    }
    pub fn setup_ready(&self) -> bool {
        self.setup.pending()
            && self.is_connected()
            && self
                .client
                .as_ref()
                .is_some_and(|c| c.get_outbox_size() < 4096)
    }
    pub fn begin_setup_pass(&mut self) {
        self.setup.begin();
    }
    pub fn setup_publish(
        &mut self,
        index: &mut usize,
        topic: &str,
        payload: &str,
        retain: bool,
        relative: bool,
    ) {
        let position = *index;
        *index += 1;
        if !self.setup.accepts(position) || !self.is_connected() {
            return;
        }
        let errors = self.publish_errors;
        if relative {
            self.publish(topic, payload, retain);
        } else {
            self.publish_raw(topic, payload, retain);
        }
        self.setup
            .complete_message(self.publish_errors == errors && self.is_connected());
    }
    pub fn end_setup_pass(&mut self, total: usize) {
        self.setup.finish(total);
    }

    pub fn setup_pending(&self) -> bool {
        self.setup.pending()
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }
}

impl MqttSink for EspMqttSink {
    fn publish(&mut self, topic: &str, payload: &str, retain: bool) {
        self.publish_raw(&format!("{}/{topic}", self.root), payload, retain);
    }
    fn publish_raw(&mut self, topic: &str, payload: &str, retain: bool) {
        if !self.is_connected() {
            self.retry = true;
            return;
        }
        if let Some(c) = self.client.as_mut() {
            if let Err(e) = c.enqueue(topic, QoS::AtLeastOnce, retain, payload.as_bytes()) {
                self.publish_errors = self.publish_errors.saturating_add(1);
                self.retry = true;
                if self.publish_errors == 1 || self.publish_errors.is_power_of_two() {
                    log::warn!(
                        "MQTT-Publish fehlgeschlagen: {e} ({} Fehler)",
                        self.publish_errors
                    );
                }
            }
        }
    }
    fn test_connection(&mut self, target: &MqttTarget) -> MqttTestResult {
        probe_mqtt(target)
    }
}

/// Single connection probe (runs in a worker thread). One MQTT connect attempt with the
/// configured TLS policy. Returns `true` if `Connected`.
fn mqtt_connect_ok(t: &MqttTarget) -> bool {
    let url = broker_url(&t.host, t.port, t.tls);
    let user = (!t.username.is_empty()).then_some(t.username.as_str());
    let mut conf = MqttClientConfiguration {
        client_id: Some("telenot-probe"),
        keep_alive_interval: Some(Duration::from_secs(10)),
        network_timeout: Duration::from_secs(8),
        username: user,
        password: t.password.as_deref().filter(|_| user.is_some()),
        ..Default::default()
    };
    let pinned = match t.pinned_cert.as_deref().map(cached_pem_nul).transpose() {
        Ok(p) => p,
        Err(_) => return false,
    };
    tls_conf(&mut conf, t.tls, pinned);
    let (_client, mut conn) = match EspMqttClient::new(&url, &conf) {
        Ok(v) => v,
        Err(_) => return false,
    };
    for _ in 0..30 {
        match conn.next() {
            Ok(ev) => match ev.payload() {
                EventPayload::Connected(_) => return true,
                EventPayload::Error(_) | EventPayload::Disconnected => return false,
                _ => {}
            },
            Err(_) => return false,
        }
    }
    false
}

/// Plain TCP reachability check (plaintext case only, to distinguish auth failures from "host gone").
fn tcp_reachable(host: &str, port: u16) -> bool {
    format!("{host}:{port}")
        .to_socket_addrs()
        .ok()
        .and_then(|mut it| it.next())
        .map(|sa| TcpStream::connect_timeout(&sa, Duration::from_secs(5)).is_ok())
        .unwrap_or(false)
}

/// Connection test WITH cause classification. Because the ESP mqtt Rust wrapper does not
/// expose a detailed failure reason, we probe in layers ourselves:
/// - MQTT `Connected` → `Ok` (+ the presented cert so the UI can show the fingerprint).
/// - Host not even TCP-reachable → `Connect`.
/// - TLS: trust is probed separately from credentials — pinned broker: fetched peer cert
///   equals the pin → `Auth`, differs → `Tls` + cert ("certificate changed, re-pin?");
///   unpinned: a *verified* handshake against the CA bundle succeeds → `Auth`, fails →
///   `Tls` + presented cert for TOFU pinning.
/// - Plaintext: TCP reachable → `Auth`.
pub fn probe_and_classify(t: &MqttTarget) -> (MqttTestResult, Option<PendingCert>) {
    if t.host.trim().is_empty() {
        return (MqttTestResult::Connect, None);
    }
    if mqtt_connect_ok(t) {
        // Show the server cert fingerprint even on success (inspection + optional pinning).
        let cert = if t.tls {
            fetch_peer_cert(&t.host, t.port)
        } else {
            None
        };
        return (MqttTestResult::Ok, cert);
    }
    // MQTT connect failed. Check reachability via a plain TCP connect (reliable, independent
    // of TLS cert fetching) — not reachable → host truly gone.
    if !tcp_reachable(&t.host, t.port) {
        return (MqttTestResult::Connect, None);
    }
    if !t.tls {
        return (MqttTestResult::Auth, None);
    }
    if let Some(pinned) = t.pinned_cert.as_deref() {
        // Pinned broker: same cert as pinned → trust is fine, credentials are wrong.
        // Different cert → rotation/MITM; hand it to the UI for an explicit re-pin.
        return match fetch_peer_cert(&t.host, t.port) {
            Some(cert) if cert.pem.trim() == pinned.trim() => (MqttTestResult::Auth, None),
            Some(cert) => (MqttTestResult::Tls, Some(cert)),
            // TCP reachable but no TLS handshake at all → port speaks no TLS.
            None => (MqttTestResult::Tls, None),
        };
    }
    // Unpinned: a verified handshake decides whether the chain is the problem.
    if tls_handshake_ca_ok(&t.host, t.port) {
        return (MqttTestResult::Auth, None);
    }
    let cert = fetch_peer_cert(&t.host, t.port);
    (MqttTestResult::Tls, cert)
}

/// Verified TLS handshake probe against the public CA bundle. `true` = the broker's chain
/// is trusted → a failing MQTT connect is a credential problem, not a cert problem.
fn tls_handshake_ca_ok(host: &str, port: u16) -> bool {
    use esp_idf_svc::sys;
    let Ok(host_c) = std::ffi::CString::new(host) else {
        return false;
    };
    unsafe {
        let mut cfg: sys::esp_tls_cfg_t = core::mem::zeroed();
        cfg.timeout_ms = 8000;
        cfg.crt_bundle_attach = Some(sys::esp_crt_bundle_attach);
        let tls = sys::esp_tls_init();
        if tls.is_null() {
            log::warn!("TLS-Probe: esp_tls_init NULL (Heap zu knapp?)");
            return false;
        }
        let ret =
            sys::esp_tls_conn_new_sync(host_c.as_ptr(), host.len() as i32, port as i32, &cfg, tls);
        sys::esp_tls_conn_destroy(tls);
        ret == 1
    }
}

/// Result only (for the `MqttSink` trait).
pub fn probe_mqtt(t: &MqttTarget) -> MqttTestResult {
    probe_and_classify(t).0
}

/// TOFU: fetches the certificate presented by the broker via an UNVERIFIED TLS handshake
/// (esp-tls/mbedtls — the high-level MQTT API does not expose the peer cert). Returns
/// fingerprint (SHA-256) + subject/issuer + PEM for pinning. `None` if no TLS handshake
/// succeeds (then it is not "untrusted TLS" but unreachable/no TLS broker).
///
/// SAFETY: deliberately without verification (Trust-On-First-Use) — the fingerprint is shown
/// to the user for inspection before pinning.
pub fn fetch_peer_cert(host: &str, port: u16) -> Option<PendingCert> {
    use esp_idf_svc::sys;
    let host_c = std::ffi::CString::new(host).ok()?;
    unsafe {
        // Without ANY verification source esp-tls refuses to connect ("No server verification
        // option set") unless the global CONFIG_ESP_TLS_SKIP_SERVER_CERT_VERIFY is on — which we
        // deliberately leave off so no other connection can silently go unverified. Instead this
        // one probe hooks the bundle-attach slot: esp-tls sets VERIFY_REQUIRED and then calls us,
        // and we downgrade just this config to VERIFY_OPTIONAL without attaching any CA. The
        // handshake then completes for self-signed certs; the cert is only read out (NO pinning
        // without user confirmation). MBEDTLS_SSL_KEEP_PEER_CERTIFICATE keeps it after the handshake.
        let mut cfg: sys::esp_tls_cfg_t = core::mem::zeroed();
        cfg.skip_common_name = true;
        cfg.timeout_ms = 8000;
        cfg.crt_bundle_attach = Some(tofu_optional_verify);

        let tls = sys::esp_tls_init();
        if tls.is_null() {
            log::warn!("TOFU: esp_tls_init NULL (Heap zu knapp?)");
            return None;
        }
        let ret =
            sys::esp_tls_conn_new_sync(host_c.as_ptr(), host.len() as i32, port as i32, &cfg, tls);
        let out = fetch_from_tls(tls, ret, host, port);
        sys::esp_tls_conn_destroy(tls);
        out
    }
}

/// `crt_bundle_attach` hook for the TOFU probe ONLY: verification becomes optional (the
/// handshake proceeds with an untrusted chain) and no CA is attached. Never use this for a
/// connection that carries data — the regular MQTT client verifies against the pin or bundle.
unsafe extern "C" fn tofu_optional_verify(
    conf: *mut core::ffi::c_void,
) -> esp_idf_svc::sys::esp_err_t {
    use esp_idf_svc::sys;
    sys::mbedtls_ssl_conf_authmode(
        conf as *mut sys::mbedtls_ssl_config,
        sys::MBEDTLS_SSL_VERIFY_OPTIONAL as core::ffi::c_int,
    );
    sys::ESP_OK
}

/// Inner part (after connect): extract the peer cert from the mbedtls context. Logs every
/// error branch so failures are immediately visible on the serial monitor.
unsafe fn fetch_from_tls(
    tls: *mut esp_idf_svc::sys::esp_tls,
    ret: i32,
    host: &str,
    port: u16,
) -> Option<PendingCert> {
    use esp_idf_svc::sys;
    if ret != 1 {
        log::warn!("TOFU: TLS-Handshake zu {host}:{port} fehlgeschlagen (ret={ret})");
        return None;
    }
    let ssl = sys::esp_tls_get_ssl_context(tls) as *const sys::mbedtls_ssl_context;
    if ssl.is_null() {
        log::warn!("TOFU: kein mbedtls-SSL-Kontext");
        return None;
    }
    let cert = sys::mbedtls_ssl_get_peer_cert(ssl);
    if cert.is_null() {
        log::warn!("TOFU: Peer-Cert NULL — MBEDTLS_SSL_KEEP_PEER_CERTIFICATE aktiv?");
        return None;
    }
    let raw_p = (*cert).raw.p as *const u8;
    let raw_len = (*cert).raw.len;
    if raw_p.is_null() || raw_len == 0 {
        log::warn!("TOFU: Peer-Cert-DER leer (len={raw_len})");
        return None;
    }
    let der = core::slice::from_raw_parts(raw_p, raw_len);
    log::info!("TOFU: Peer-Cert geholt ({raw_len} B DER) von {host}:{port}");
    Some(PendingCert {
        sha256: sha256_hex(der),
        subject: dn_string(&(*cert).subject),
        issuer: dn_string(&(*cert).issuer),
        pem: der_to_pem(der),
    })
}

/// SHA-256 as an `AA:BB:…` hex fingerprint. Pure Rust: the mbedtls one-shot is a legacy
/// API that Mbed TLS 4 (ESP-IDF 6) no longer exposes.
fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// mbedtls distinguished name (subject/issuer) as a human-readable string.
fn dn_string(dn: *const esp_idf_svc::sys::mbedtls_x509_name) -> String {
    let mut buf = [0 as core::ffi::c_char; 256];
    unsafe {
        let n = esp_idf_svc::sys::mbedtls_x509_dn_gets(buf.as_mut_ptr(), buf.len(), dn);
        if n < 0 {
            return String::new();
        }
        core::ffi::CStr::from_ptr(buf.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

/// DER → PEM (standard certificate format, 64-character lines) — for storing/pinning.
fn der_to_pem(der: &[u8]) -> String {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}
