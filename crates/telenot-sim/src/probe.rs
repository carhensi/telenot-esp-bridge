//! Bounded GMS link diagnosis for the complex 400 (issue #39).
//! Default: ACK-only. Opt-in experiments send at most a few SEND_NORM frames and, with
//! `--takeover`, one read-only occupancy query. Never control commands or clock setting.

use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};
use telenot_protocol::{
    encode_belegt_query, encode_send_norm, FehlerCode, Frame, FrameDecoder, Function, MeldungsArt,
    CONF_ACK_FRAME,
};

/// Line must be quiet this long before the probe claims the link (panel keeps priority).
const TAKEOVER_QUIET_MS: u64 = 200;
/// Time the panel gets to confirm our SEND_NORM.
const TAKEOVER_ACK_TIMEOUT_MS: u64 = 1_000;
/// Time the panel gets to answer the occupancy query (two telegrams, 0x71 + 0x72).
const TAKEOVER_QUERY_TIMEOUT_MS: u64 = 4_000;
/// Bounded retries after collisions or missing confirmation.
const TAKEOVER_MAX_ATTEMPTS: u8 = 3;

struct Options {
    target: String,
    duration: Duration,
    restart_resync: bool,
    takeover: bool,
    trace: Option<String>,
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

impl Options {
    fn parse(args: &[String]) -> io::Result<Self> {
        let Some(target) = args.first().filter(|s| !s.starts_with('-')) else {
            return Err(invalid("probe braucht <host:port>"));
        };
        let mut options = Self {
            target: target.clone(),
            duration: Duration::from_secs(30),
            restart_resync: false,
            takeover: false,
            trace: None,
        };
        let mut duration_set = false;
        let mut rest = args[1..].iter();
        while let Some(flag) = rest.next() {
            match flag.as_str() {
                "--restart-resync" if !options.restart_resync => options.restart_resync = true,
                "--takeover" if !options.takeover => options.takeover = true,
                "--duration" if !duration_set => {
                    let seconds = rest
                        .next()
                        .and_then(|value| value.parse::<u64>().ok())
                        .filter(|seconds| (1..=300).contains(seconds))
                        .ok_or_else(|| invalid("--duration braucht 1–300 Sekunden"))?;
                    options.duration = Duration::from_secs(seconds);
                    duration_set = true;
                }
                "--trace" if options.trace.is_none() => {
                    options.trace = Some(
                        rest.next()
                            .filter(|s| !s.starts_with('-'))
                            .ok_or_else(|| invalid("--trace braucht einen neuen Dateipfad"))?
                            .clone(),
                    );
                }
                _ => {
                    return Err(invalid(format!(
                        "Unbekannte oder doppelte Probe-Option: {flag}"
                    )))
                }
            }
        }
        if options.restart_resync && options.takeover {
            return Err(invalid(
                "--restart-resync und --takeover nur in getrennten Läufen verwenden",
            ));
        }
        Ok(options)
    }
}

/// Stream the transcript to stdout and optionally to a new file; never hold a full capture.
struct Transcript {
    file: Option<BufWriter<File>>,
}

impl Write for Transcript {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if let Some(file) = &mut self.file {
            file.write_all(bytes)?;
        }
        io::stdout().write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(file) = &mut self.file {
            file.flush()?;
        }
        io::stdout().flush()
    }
}

#[derive(Default)]
struct Counts {
    frames: u64,
    frame_errors: u64,
    record_errors: u64,
    polls: u64,
    data: u64,
    acks_rx: u64,
    naks_rx: u64,
    restarts: u64,
    inputs: u64,
    outputs: u64,
    occupancy: u64,
    inputs_after_resync: u64,
    outputs_after_resync: u64,
    acks_tx: u64,
    occupancy_after_query: u64,
    errors_after_query: u64,
}

/// One-shot link takeover: SEND_NORM in a quiet phase, then one read-only query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Takeover {
    Off,
    Waiting,
    NormSent { at: u64 },
    QuerySent { at: u64 },
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TakeoverOutcome {
    NotTried,
    NoConfirmation,
    PanelKeptPriority,
    Rejected(u8),
    Accepted,
}

struct Probe {
    decoder: FrameDecoder,
    counts: Counts,
    panel_errors: [u64; 256],
    restart_resync: bool,
    resync_sent: bool,
    takeover: Takeover,
    takeover_attempts: u8,
    takeover_outcome: TakeoverOutcome,
    query_sent: bool,
    last_rx: Option<u64>,
}

impl Probe {
    fn new(restart_resync: bool) -> Self {
        Self {
            decoder: FrameDecoder::new(),
            counts: Counts::default(),
            panel_errors: [0; 256],
            restart_resync,
            resync_sent: false,
            takeover: Takeover::Off,
            takeover_attempts: 0,
            takeover_outcome: TakeoverOutcome::NotTried,
            query_sent: false,
            last_rx: None,
        }
    }

    fn with_takeover() -> Self {
        Self {
            takeover: Takeover::Waiting,
            ..Self::new(false)
        }
    }

    /// Called while the line is idle (read timeout). Drives the takeover state machine.
    fn idle(
        &mut self,
        clock: &impl Fn() -> u64,
        transport: &mut impl Write,
        log: &mut impl Write,
    ) -> io::Result<()> {
        let now = clock();
        match self.takeover {
            Takeover::Waiting => {
                // Only after the link has proven alive (we ACKed the panel at least once).
                let quiet = self
                    .last_rx
                    .is_some_and(|t| now.saturating_sub(t) >= TAKEOVER_QUIET_MS);
                if self.counts.acks_tx > 0 && quiet {
                    let mut bytes = [0; 8];
                    let n = encode_send_norm(&mut bytes).expect("SEND_NORM fits eight bytes");
                    send(transport, log, clock, &bytes[..n])?;
                    self.takeover_attempts += 1;
                    self.takeover = Takeover::NormSent { at: clock() };
                    writeln!(
                        log,
                        "{:08} TAKEOVER SEND_NORM gesendet (Versuch {}/{})",
                        clock(),
                        self.takeover_attempts,
                        TAKEOVER_MAX_ATTEMPTS
                    )?;
                }
            }
            Takeover::NormSent { at } if now.saturating_sub(at) > TAKEOVER_ACK_TIMEOUT_MS => {
                writeln!(log, "{now:08} TAKEOVER keine Quittung auf SEND_NORM")?;
                self.retry_or_finish(TakeoverOutcome::NoConfirmation);
            }
            Takeover::QuerySent { at } if now.saturating_sub(at) > TAKEOVER_QUERY_TIMEOUT_MS => {
                writeln!(log, "{now:08} TAKEOVER Antwortfenster der Abfrage beendet")?;
                self.takeover = Takeover::Done;
            }
            _ => {}
        }
        Ok(())
    }

    fn retry_or_finish(&mut self, outcome: TakeoverOutcome) {
        self.takeover_outcome = outcome;
        self.takeover = if self.takeover_attempts < TAKEOVER_MAX_ATTEMPTS {
            Takeover::Waiting
        } else {
            Takeover::Done
        };
    }

    fn receive(
        &mut self,
        clock: &impl Fn() -> u64,
        bytes: &[u8],
        transport: &mut impl Write,
        log: &mut impl Write,
    ) -> io::Result<()> {
        let now = clock();
        self.last_rx = Some(now);
        // All frames already in this RX chunk predate any SEND_NORM it might trigger.
        let received_after_resync = self.resync_sent;
        writeln!(log, "{now:08} RX {}", super::hexlower(bytes))?;
        // A 260-byte incomplete frame + this chunk must fit the 512-byte decoder buffer.
        for chunk in bytes.chunks(128) {
            self.decoder.feed(chunk);
            while let Some(event) = self.decoder.next_frame() {
                match event {
                    Ok(frame) => {
                        self.on_frame(clock, received_after_resync, &frame, transport, log)?
                    }
                    Err(error) => {
                        self.counts.frame_errors += 1;
                        writeln!(log, "{now:08} FRAME-ERR {error:?}")?;
                    }
                }
            }
        }
        Ok(())
    }

    fn on_frame(
        &mut self,
        clock: &impl Fn() -> u64,
        received_after_resync: bool,
        frame: &Frame,
        transport: &mut impl Write,
        log: &mut impl Write,
    ) -> io::Result<()> {
        let now = clock();
        self.counts.frames += 1;
        let function = frame.function();
        writeln!(
            log,
            "{now:08} FRAME {function:?} C={:02X?} A={:02X?}",
            frame.control(),
            frame.address_byte()
        )?;
        match function {
            Some(Function::SendNorm) => self.counts.polls += 1,
            Some(Function::SendNdat) => self.counts.data += 1,
            Some(Function::ConfirmAck) => self.counts.acks_rx += 1,
            Some(Function::ConfirmNak) => self.counts.naks_rx += 1,
            _ => {}
        }

        let mut restart = false;
        let mut valid_records = true;
        for record in frame.records() {
            let record = match record {
                Ok(record) => record,
                Err(error) => {
                    self.counts.record_errors += 1;
                    valid_records = false;
                    writeln!(log, "{now:08} RECORD-ERR {error:?}")?;
                    continue;
                }
            };
            if let Some(error) = record.as_fehler() {
                self.panel_errors[record.payload[1] as usize] += 1;
                self.counts.errors_after_query += u64::from(self.query_sent);
                writeln!(
                    log,
                    "{now:08} PANEL-ERR 0x{:02X} {:?}",
                    record.payload[1], error.fehlercode
                )?;
            }
            if function != Some(Function::SendNdat) {
                continue;
            }
            if let Some(message) = record.as_meldung() {
                if message.kind() == MeldungsArt::Neustart {
                    self.counts.restarts += 1;
                    // Restrict the experiment to the documented central restart indication.
                    restart |= record.payload.len() == 5
                        && message.geraet_bereich == 0
                        && message.address() == 0xFFFF
                        && message.adresserweiterung == 1
                        && message.meldungsart == 0x53;
                    writeln!(
                        log,
                        "{now:08} NEUSTART-MELDUNG (kein Beleg für erneuten Neustart)"
                    )?;
                }
            }
            if let Some(block) = record.as_block_status() {
                writeln!(
                    log,
                    "{now:08} BLOCKSTATUS Gerät={} Basis=0x{:04X} Erweiterung=0x{:02X} Bytes={}",
                    block.geraet_bereich,
                    block.base_address(),
                    block.adresserweiterung,
                    block.status.len()
                )?;
                if !block.status.is_empty() {
                    match block.adresserweiterung {
                        0x01 => {
                            self.counts.inputs += 1;
                            self.counts.inputs_after_resync += u64::from(received_after_resync);
                        }
                        0x02 => {
                            self.counts.outputs += 1;
                            self.counts.outputs_after_resync += u64::from(received_after_resync);
                        }
                        0x71 | 0x72 => {
                            self.counts.occupancy += 1;
                            self.counts.occupancy_after_query += u64::from(self.query_sent);
                        }
                        _ => {}
                    }
                }
            }
        }

        if let Takeover::NormSent { .. } = self.takeover {
            match function {
                // The panel confirmed our SEND_NORM: we are master for one cycle.
                Some(Function::ConfirmAck) if frame.address_byte() == Some(2) => {
                    let error = frame
                        .records()
                        .flatten()
                        .find_map(|r| r.as_fehler().map(|_| r.payload[1]));
                    if let Some(code) = error {
                        writeln!(
                            log,
                            "{now:08} TAKEOVER SEND_NORM mit Fehlersatz 0x{code:02X} quittiert"
                        )?;
                        self.takeover_outcome = TakeoverOutcome::Rejected(code);
                        self.takeover = Takeover::Done;
                    } else {
                        self.takeover_outcome = TakeoverOutcome::Accepted;
                        let mut bytes = [0; 32];
                        let n = encode_belegt_query(&mut bytes).expect("query fits");
                        send(transport, log, clock, &bytes[..n])?;
                        self.query_sent = true;
                        self.takeover = Takeover::QuerySent { at: clock() };
                        writeln!(
                            log,
                            "{:08} TAKEOVER quittiert → eine Belegt-Leseabfrage gesendet",
                            clock()
                        )?;
                    }
                    return Ok(());
                }
                // Collision: the panel's own SEND_NORM has priority; answer it normally.
                Some(Function::SendNorm) => {
                    writeln!(
                        log,
                        "{now:08} TAKEOVER Zentrale behält Vorrang (eigenes SEND_NORM)"
                    )?;
                    self.retry_or_finish(TakeoverOutcome::PanelKeptPriority);
                }
                _ => {}
            }
        }

        // Match the normal ACK policy, including unknown records. Never ACK an ACK/NAK.
        if frame.address_byte().is_some()
            && matches!(function, Some(Function::SendNorm | Function::SendNdat))
        {
            send(transport, log, clock, &CONF_ACK_FRAME)?;
            self.counts.acks_tx += 1;
            if self.restart_resync
                && !self.resync_sent
                && restart
                && valid_records
                && frame.address_byte() == Some(2)
                && frame.control().is_some_and(|c| c & 0x40 != 0)
            {
                let mut bytes = [0; 8];
                let length = encode_send_norm(&mut bytes).expect("SEND_NORM fits eight bytes");
                send(transport, log, clock, &bytes[..length])?;
                self.resync_sent = true;
                writeln!(
                    log,
                    "{:08} RESYNC einmaliges SEND_NORM nach Neustart-ACK gesendet",
                    clock()
                )?;
            }
        }
        Ok(())
    }

    fn summary(&self, log: &mut impl Write) -> io::Result<()> {
        let c = &self.counts;
        writeln!(log, "Zusammenfassung:")?;
        writeln!(
            log,
            "Frames={} Rahmenfehler={} Satzfehler={}",
            c.frames, c.frame_errors, c.record_errors
        )?;
        writeln!(
            log,
            "SEND_NORM={} SEND_NDAT={} ACK_RX={} NAK_RX={} ACK_TX={}",
            c.polls, c.data, c.acks_rx, c.naks_rx, c.acks_tx
        )?;
        writeln!(
            log,
            "Neustartmeldungen={} Blockstatus_Eingänge={} Blockstatus_Ausgänge={} Belegtstatus={}",
            c.restarts, c.inputs, c.outputs, c.occupancy
        )?;
        if self.takeover == Takeover::Off {
            writeln!(log, "SEND_NORM_TX={} Blockstatus_nach_Resync_Eingänge={} Blockstatus_nach_Resync_Ausgänge={}", u8::from(self.resync_sent), c.inputs_after_resync, c.outputs_after_resync)?;
        }
        if self.takeover != Takeover::Off {
            let outcome = match self.takeover_outcome {
                TakeoverOutcome::NotTried => {
                    "nicht versucht (Leitung nie ruhig oder kein Poll quittiert)".to_string()
                }
                TakeoverOutcome::NoConfirmation => "keine Quittung der Zentrale".to_string(),
                TakeoverOutcome::PanelKeptPriority => {
                    "Zentrale behielt Vorrang (Kollision)".to_string()
                }
                TakeoverOutcome::Rejected(code) => format!(
                    "mit Fehlersatz 0x{code:02X} {:?} abgelehnt",
                    FehlerCode::from_code(code)
                ),
                TakeoverOutcome::Accepted => "angenommen, Leseabfrage gesendet".to_string(),
            };
            writeln!(
                log,
                "Takeover: Versuche={} Ergebnis: {outcome}",
                self.takeover_attempts
            )?;
            if self.query_sent {
                writeln!(
                    log,
                    "Antwort auf Leseabfrage: Belegtstatus={} Fehlersätze={}{}",
                    c.occupancy_after_query,
                    c.errors_after_query,
                    if c.occupancy_after_query == 0 && c.errors_after_query == 0 {
                        " (keine Antwort beobachtet)"
                    } else {
                        ""
                    }
                )?;
            }
        }
        for (code, count) in self
            .panel_errors
            .iter()
            .enumerate()
            .filter(|(_, count)| **count > 0)
        {
            writeln!(
                log,
                "Panel-Fehler 0x{code:02X} {:?}: {count}",
                FehlerCode::from_code(code as u8)
            )?;
        }
        if c.inputs == 0 && c.outputs == 0 {
            writeln!(
                log,
                "Kein zyklischer Blockstatus beobachtet; Anlagenzustand unbekannt."
            )?;
        }
        if self.restart_resync && !self.resync_sent {
            writeln!(
                log,
                "Kein SEND_NORM erfolgreich gesendet; Auslöser bzw. TX-Fehler im Mitschnitt prüfen."
            )?;
        }
        writeln!(log, "Blockstatus-Zähler belegen empfangene Datensätze, keine vollständige Synchronisation oder Fehlerbehebung.")
    }
}

fn send(
    transport: &mut impl Write,
    log: &mut impl Write,
    clock: &impl Fn() -> u64,
    bytes: &[u8],
) -> io::Result<()> {
    match transport.write_all(bytes) {
        Ok(()) => writeln!(log, "{:08} TX {}", clock(), super::hexlower(bytes)),
        Err(error) => {
            writeln!(
                log,
                "{:08} TX-ERR {} {error} (Teilübertragung möglich)",
                clock(),
                super::hexlower(bytes)
            )?;
            Err(error)
        }
    }
}

pub(super) fn run(args: &[String]) -> io::Result<()> {
    let options = Options::parse(args)?;
    let mut log = Transcript {
        file: options
            .trace
            .as_ref()
            .map(|path| {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(path)
                    .map(BufWriter::new)
            })
            .transpose()?,
    };
    writeln!(
        log,
        "GMS-Probe v2 | Dauer={}s | restart_resync={} | takeover={}",
        options.duration.as_secs(),
        options.restart_resync,
        options.takeover
    )?;
    writeln!(
        log,
        "Nur Quittungen{}; keine Steuerbefehle oder Zeitstellung.",
        if options.restart_resync {
            " + höchstens ein SEND_NORM nach Neustartmeldung (experimentell)"
        } else if options.takeover {
            " + höchstens 3× SEND_NORM in Ruhephasen und eine Belegt-Leseabfrage (experimentell)"
        } else {
            ""
        }
    )?;
    writeln!(log, "Zeit: monotone Millisekunden seit TCP-Verbindung; RX=TCP-Chunks, TX=Zeit nach Transportannahme, keine Messung am RS232-Draht.")?;
    writeln!(
        log,
        "Decoder: lange 0x68-Rahmen; E5/Kurzrahmen bleiben nur im Rohmitschnitt sichtbar."
    )?;
    let mut stream = None;
    let mut last_error = invalid("Keine Zieladresse auflösbar");
    for address in options.target.to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, Duration::from_secs(5)) {
            Ok(connection) => {
                stream = Some(connection);
                break;
            }
            Err(error) => last_error = error,
        }
    }
    let mut stream = stream.ok_or(last_error)?;
    stream.set_nodelay(true)?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let start = Instant::now();
    let mut probe = if options.takeover {
        Probe::with_takeover()
    } else {
        Probe::new(options.restart_resync)
    };
    let result = (|| {
        let mut bytes = [0; 256];
        while let Some(remaining) = options.duration.checked_sub(start.elapsed()) {
            if remaining.is_zero() {
                break;
            }
            stream.set_read_timeout(Some(remaining.min(Duration::from_millis(100))))?;
            match stream.read(&mut bytes) {
                Ok(0) => {
                    writeln!(
                        log,
                        "{:08} EOF Gegenstelle hat die Verbindung geschlossen",
                        start.elapsed().as_millis()
                    )?;
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Probe vorzeitig beendet",
                    ));
                }
                Ok(n) => probe.receive(
                    &|| start.elapsed().as_millis() as u64,
                    &bytes[..n],
                    &mut stream,
                    &mut log,
                )?,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    probe.idle(
                        &|| start.elapsed().as_millis() as u64,
                        &mut stream,
                        &mut log,
                    )?
                }
                Err(error) => return Err(error),
            }
        }
        writeln!(
            log,
            "{:08} ENDE Zeitlimit erreicht",
            start.elapsed().as_millis()
        )
    })();
    if let Err(error) = &result {
        writeln!(log, "Abbruch: {error}")?;
    }
    probe.summary(&mut log)?;
    log.flush()?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use telenot_protocol::encode_frame;

    fn frame(body: &[u8]) -> Vec<u8> {
        let mut bytes = [0; 261];
        let n = encode_frame(body, &mut bytes).unwrap();
        bytes[..n].to_vec()
    }

    fn restart() -> Vec<u8> {
        // Synthetic event: no private timestamp, identifier or house data.
        frame(&[0x73, 2, 5, 2, 0, 0xFF, 0xFF, 1, 0x53])
    }

    fn receive(probe: &mut Probe, bytes: &[u8]) -> Vec<u8> {
        let mut tx = Vec::new();
        probe
            .receive(&|| 100, bytes, &mut tx, &mut Vec::new())
            .unwrap();
        tx
    }

    #[test]
    fn baseline_acks_repeated_restarts_and_unknown_records_only() {
        let mut probe = Probe::new(false);
        for _ in 0..5 {
            assert_eq!(receive(&mut probe, &frame(&[0x40, 2])), CONF_ACK_FRAME);
            assert_eq!(receive(&mut probe, &restart()), CONF_ACK_FRAME);
        }
        assert_eq!(
            receive(&mut probe, &frame(&[0x73, 2, 1, 0xEE, 42])),
            CONF_ACK_FRAME
        );
        assert!(!probe.resync_sent);
        assert_eq!(probe.counts.restarts, 5);
        assert_eq!((probe.counts.inputs, probe.counts.outputs), (0, 0));
    }

    #[test]
    fn fragmented_restart_acks_then_resyncs_once_even_without_confirmation() {
        let mut probe = Probe::new(true);
        let bytes = restart();
        for byte in &bytes[..bytes.len() - 1] {
            assert!(receive(&mut probe, &[*byte]).is_empty());
        }
        let mut expected = CONF_ACK_FRAME.to_vec();
        expected.extend_from_slice(&[0x68, 2, 2, 0x68, 0x40, 2, 0x42, 0x16]);
        assert_eq!(receive(&mut probe, &bytes[bytes.len() - 1..]), expected);
        for _ in 0..10 {
            assert_eq!(receive(&mut probe, &bytes), CONF_ACK_FRAME);
        }
        assert!(receive(&mut probe, &CONF_ACK_FRAME).is_empty());
        assert!(receive(&mut probe, &frame(&[1, 2])).is_empty());
        assert_eq!(probe.counts.acks_tx, 11);
    }

    #[test]
    fn malformed_or_unrelated_events_do_not_trigger_resync() {
        let mut probe = Probe::new(true);
        let mut corrupt = restart();
        corrupt[4] ^= 0x10;
        assert!(receive(&mut probe, &corrupt).is_empty());
        assert!(probe.counts.frame_errors > 0);
        for body in [
            vec![0x73, 2, 5, 2, 0, 0xFF, 0xFF, 1, 0x53, 5, 0x54],
            vec![0x73, 2, 5, 2, 0, 0, 1, 1, 0x53],
            vec![0x73, 2, 5, 2, 0, 0xFF, 0xFF, 1, 0x22],
            vec![0x73, 2, 5, 2, 0, 0xFF, 0xFF, 1, 0xD3],
            vec![0x73, 2, 5, 2, 1, 0xFF, 0xFF, 1, 0x53],
            vec![0x73, 1, 5, 2, 0, 0xFF, 0xFF, 1, 0x53],
        ] {
            assert_eq!(receive(&mut probe, &frame(&body)), CONF_ACK_FRAME);
        }
        assert!(!probe.resync_sent);
        assert_eq!(probe.counts.record_errors, 1);
    }

    #[test]
    fn ack_errors_and_occupancy_are_not_cyclic_status_or_resync_success() {
        let mut probe = Probe::new(true);
        receive(&mut probe, &restart());
        let error = frame(&[0, 2, 2, 0x11, 0, 0]);
        assert!(receive(&mut probe, &error).is_empty());
        assert_eq!(probe.panel_errors[0], 1);
        receive(&mut probe, &frame(&[0x73, 2, 5, 0x24, 0, 0, 0, 0x71, 0xFF]));
        assert_eq!(probe.counts.occupancy, 1);
        assert_eq!((probe.counts.inputs, probe.counts.outputs), (0, 0));
        let mut summary = Vec::new();
        probe.summary(&mut summary).unwrap();
        assert!(String::from_utf8(summary)
            .unwrap()
            .contains("Anlagenzustand unbekannt"));
        for ext in [1, 2] {
            receive(&mut probe, &frame(&[0x73, 2, 5, 0x24, 0, 0, 0, ext, 0xFF]));
        }
        assert_eq!(
            (
                probe.counts.inputs_after_resync,
                probe.counts.outputs_after_resync
            ),
            (1, 1)
        );
    }

    #[test]
    fn coalesced_status_predates_resync_and_large_bursts_are_drained() {
        let mut probe = Probe::new(true);
        let mut burst = restart();
        let status = frame(&[0x73, 2, 5, 0x24, 0, 0, 0, 1, 0xFF]);
        for _ in 0..100 {
            burst.extend_from_slice(&status);
        }
        let tx = receive(&mut probe, &burst);
        assert_eq!(tx.len(), 102 * 8, "101 ACKs and exactly one SEND_NORM");
        assert_eq!(probe.counts.inputs, 100);
        assert_eq!(probe.counts.inputs_after_resync, 0);
        assert_eq!(probe.counts.frame_errors, 0);
        receive(&mut probe, &status);
        assert_eq!(probe.counts.inputs_after_resync, 1);
    }

    #[test]
    fn maximum_frame_fragment_survives_following_tcp_burst() {
        let mut probe = Probe::new(false);
        let mut body = vec![0x73, 2, 251, 0x54];
        body.extend_from_slice(&[b'X'; 251]);
        let large = frame(&body);
        assert!(receive(&mut probe, &large[..260]).is_empty());
        let mut tail = vec![large[260]];
        for _ in 0..30 {
            tail.extend_from_slice(&CONF_ACK_FRAME);
        }
        assert_eq!(receive(&mut probe, &tail), CONF_ACK_FRAME);
        assert_eq!(probe.counts.frame_errors, 0);
        assert_eq!(probe.counts.frames, 31);
    }

    #[test]
    fn tx_timestamps_are_taken_after_each_transport_write() {
        use std::cell::Cell;

        let time = Cell::new(100);
        struct TimedWriter<'a>(&'a Cell<u64>);
        impl Write for TimedWriter<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.set(self.0.get() + 7);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut log = Vec::new();
        Probe::new(true)
            .receive(
                &|| time.get(),
                &restart(),
                &mut TimedWriter(&time),
                &mut log,
            )
            .unwrap();
        let log = String::from_utf8(log).unwrap();
        assert!(log.contains("00000100 RX "));
        assert!(log.contains("00000107 TX 6802026800020216"));
        assert!(log.contains("00000114 TX 6802026840024216"));
    }

    #[test]
    fn failed_ack_never_sends_resync_and_transcript_keeps_failure() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut probe = Probe::new(true);
        let mut log = Vec::new();
        assert!(probe
            .receive(&|| 123, &restart(), &mut Broken, &mut log)
            .is_err());
        assert!(!probe.resync_sent);
        assert_eq!(probe.counts.acks_tx, 0);
        let text = String::from_utf8(log).unwrap();
        assert!(text.contains("00000123 RX "));
        assert!(text.contains("00000123 TX-ERR 6802026800020216"));
    }

    #[test]
    fn cli_rejects_control_flags_and_unbounded_runs() {
        let parse = |values: &[&str]| {
            Options::parse(&values.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        for flags in [
            vec!["localhost:1234", "--pin", "1234"],
            vec!["localhost:1234", "--duration", "0"],
            vec!["localhost:1234", "--duration", "301"],
            vec!["localhost:1234", "--restart-resync", "--restart-resync"],
            vec!["localhost:1234", "--trace"],
        ] {
            assert!(parse(&flags).is_err());
        }
        let default = parse(&["localhost:1234"]).unwrap();
        assert!(!default.restart_resync);
        assert_eq!(default.duration, Duration::from_secs(30));
    }

    fn poll() -> Vec<u8> {
        frame(&[0x40, 2])
    }

    fn idle_at(probe: &mut Probe, now: u64) -> (Vec<u8>, String) {
        let mut tx = Vec::new();
        let mut log = Vec::new();
        probe.idle(&|| now, &mut tx, &mut log).unwrap();
        (tx, String::from_utf8(log).unwrap())
    }

    fn rx_at(probe: &mut Probe, now: u64, bytes: &[u8]) -> Vec<u8> {
        let mut tx = Vec::new();
        probe
            .receive(&|| now, bytes, &mut tx, &mut Vec::new())
            .unwrap();
        tx
    }

    const SEND_NORM: [u8; 8] = [0x68, 2, 2, 0x68, 0x40, 2, 0x42, 0x16];

    #[test]
    fn takeover_waits_for_live_link_and_quiet_line() {
        let mut probe = Probe::with_takeover();
        assert!(idle_at(&mut probe, 5_000).0.is_empty(), "no RX yet");
        assert_eq!(rx_at(&mut probe, 1_000, &poll()), CONF_ACK_FRAME);
        assert!(
            idle_at(&mut probe, 1_150).0.is_empty(),
            "line not quiet yet"
        );
        assert_eq!(idle_at(&mut probe, 1_200).0, SEND_NORM);
        assert_eq!(probe.takeover_attempts, 1);
    }

    #[test]
    fn accepted_takeover_sends_exactly_one_read_only_query() {
        let mut probe = Probe::with_takeover();
        rx_at(&mut probe, 0, &poll());
        idle_at(&mut probe, 300);
        let tx = rx_at(&mut probe, 320, &CONF_ACK_FRAME);
        let mut query = [0; 32];
        let n = encode_belegt_query(&mut query).unwrap();
        assert_eq!(tx, &query[..n], "query only, no ACK of the ACK");
        assert_eq!(probe.takeover_outcome, TakeoverOutcome::Accepted);
        // Occupancy answer is ACKed normally and counted as the query response.
        let answer = frame(&[0x73, 2, 5, 0x24, 0, 0, 0, 0x71, 0xFF]);
        assert_eq!(rx_at(&mut probe, 900, &answer), CONF_ACK_FRAME);
        assert_eq!(probe.counts.occupancy_after_query, 1);
        // Never a second query or SEND_NORM, even much later.
        rx_at(&mut probe, 1_000, &CONF_ACK_FRAME);
        idle_at(&mut probe, 6_000);
        assert_eq!(probe.takeover, Takeover::Done);
        assert!(idle_at(&mut probe, 60_000).0.is_empty());
        let mut summary = Vec::new();
        probe.summary(&mut summary).unwrap();
        let summary = String::from_utf8(summary).unwrap();
        assert!(summary.contains("angenommen"));
        assert!(summary.contains("Belegtstatus=1"));
    }

    #[test]
    fn rejected_takeover_reports_error_code_and_stops() {
        let mut probe = Probe::with_takeover();
        rx_at(&mut probe, 0, &poll());
        idle_at(&mut probe, 300);
        let rejected = frame(&[0, 2, 2, 0x11, 0, 0x01]);
        assert!(rx_at(&mut probe, 320, &rejected).is_empty());
        assert_eq!(probe.takeover_outcome, TakeoverOutcome::Rejected(0x01));
        assert_eq!(probe.takeover, Takeover::Done);
        assert!(!probe.query_sent);
        assert!(idle_at(&mut probe, 10_000).0.is_empty());
    }

    #[test]
    fn panel_priority_and_silence_are_retried_at_most_three_times() {
        let mut probe = Probe::with_takeover();
        rx_at(&mut probe, 0, &poll());
        let mut sent = 0;
        let mut now = 0;
        for round in 0..10 {
            now += 300;
            if idle_at(&mut probe, now).0 == SEND_NORM {
                sent += 1;
            }
            now += 50;
            if round % 2 == 0 {
                // Collision: panel polls again; it keeps priority and gets its ACK.
                assert_eq!(rx_at(&mut probe, now, &poll()), CONF_ACK_FRAME);
            } else {
                now += TAKEOVER_ACK_TIMEOUT_MS + 1;
                idle_at(&mut probe, now);
            }
        }
        assert_eq!(sent, 3);
        assert_eq!(probe.takeover, Takeover::Done);
        assert!(!probe.query_sent);
    }

    #[test]
    fn cli_keeps_experiments_separate() {
        let parse = |values: &[&str]| {
            Options::parse(&values.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert!(parse(&["h:1", "--takeover"]).unwrap().takeover);
        assert!(parse(&["h:1", "--takeover", "--takeover"]).is_err());
        assert!(parse(&["h:1", "--takeover", "--restart-resync"]).is_err());
    }
}
