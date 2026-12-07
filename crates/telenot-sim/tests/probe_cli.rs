//! Exercise the actual CLI against a synthetic TCP panel, including timeout/EOF handling.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use telenot_protocol::{encode_frame, CONF_ACK_FRAME};

const SEND_NORM: [u8; 8] = [0x68, 2, 2, 0x68, 0x40, 2, 0x42, 0x16];

fn frame(body: &[u8]) -> Vec<u8> {
    let mut buffer = [0; 261];
    let length = encode_frame(body, &mut buffer).unwrap();
    buffer[..length].to_vec()
}

fn connect(resync: bool) -> (Child, TcpStream) {
    connect_with_trace(resync, None)
}

fn connect_with_trace(resync: bool, trace: Option<&Path>) -> (Child, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_telenot-sim"));
    command.args([
        "probe",
        &listener.local_addr().unwrap().to_string(),
        "--duration",
        "1",
    ]);
    if resync {
        command.arg("--restart-resync");
    }
    if let Some(path) = trace {
        command.arg("--trace").arg(path);
    }
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                // macOS inherits O_NONBLOCK from the listening socket.
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                return (child, stream);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let output = child.wait_with_output().unwrap();
                    panic!(
                        "Probe verbindet nicht: {}",
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("accept: {error}"),
        }
    }
}

fn expect(stream: &mut TcpStream, expected: &[u8]) {
    let mut bytes = vec![0; expected.len()];
    stream.read_exact(&mut bytes).unwrap();
    assert_eq!(bytes, expected);
}

#[test]
fn baseline_and_experiment_have_exact_wire_sequences_and_no_stdin_commands() {
    for resync in [false, true] {
        let (mut child, mut stream) = connect(resync);
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"arm_away\ndisarm\nreset\n")
            .unwrap();
        stream.write_all(&SEND_NORM).unwrap();
        expect(&mut stream, &CONF_ACK_FRAME);
        let restart = frame(&[0x73, 2, 5, 2, 0, 0xFF, 0xFF, 1, 0x53]);
        // A TCP read boundary need not coincide with a telegram boundary.
        stream.write_all(&restart[..4]).unwrap();
        stream.write_all(&restart[4..]).unwrap();
        expect(&mut stream, &CONF_ACK_FRAME);
        if resync {
            expect(&mut stream, &SEND_NORM);
            stream.write_all(&CONF_ACK_FRAME).unwrap();
        }
        stream.write_all(&restart).unwrap();
        expect(&mut stream, &CONF_ACK_FRAME);
        for extension in [1, 2] {
            stream
                .write_all(&frame(&[0x73, 2, 5, 0x24, 0, 0, 0, extension, 0xFF]))
                .unwrap();
            expect(&mut stream, &CONF_ACK_FRAME);
        }
        let mut extra = Vec::new();
        stream.read_to_end(&mut extra).unwrap();
        assert!(extra.is_empty(), "no ACK loop, retries or control commands");
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let log = String::from_utf8(output.stdout).unwrap();
        assert!(log.contains("ENDE Zeitlimit erreicht"));
        assert!(log.contains("Neustartmeldungen=2 Blockstatus_Eingänge=1 Blockstatus_Ausgänge=1"));
        assert!(log.contains(&format!("SEND_NORM_TX={}", u8::from(resync))));
        assert!(log.contains(" TX 6802026800020216"));
    }
}

#[test]
fn silent_panel_expires_without_sending_or_claiming_status() {
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let trace =
        std::env::temp_dir().join(format!("telenot-probe-{}-{nonce}.log", std::process::id()));
    let (child, mut stream) = connect_with_trace(true, Some(&trace));
    let mut received = Vec::new();
    stream.read_to_end(&mut received).unwrap();
    assert!(received.is_empty());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(std::fs::read(&trace).unwrap(), output.stdout);
    // Existing captures must be rejected before attempting a connection.
    let retry = Command::new(env!("CARGO_BIN_EXE_telenot-sim"))
        .args(["probe", "127.0.0.1:0", "--trace"])
        .arg(&trace)
        .output()
        .unwrap();
    assert!(!retry.status.success());
    assert_eq!(std::fs::read(&trace).unwrap(), output.stdout);
    std::fs::remove_file(trace).unwrap();
    let log = String::from_utf8(output.stdout).unwrap();
    assert!(log.contains("SEND_NORM_TX=0"));
    assert!(log.contains("Anlagenzustand unbekannt"));
}

#[test]
fn early_disconnect_keeps_summary_and_returns_failure() {
    let (child, mut stream) = connect(true);
    stream.write_all(&SEND_NORM).unwrap();
    expect(&mut stream, &CONF_ACK_FRAME);
    drop(stream);
    let output = child.wait_with_output().unwrap();
    assert!(!output.status.success());
    let log = String::from_utf8(output.stdout).unwrap();
    assert!(log.contains("EOF Gegenstelle"));
    assert!(log.contains("ACK_TX=1"));
    assert!(log.contains("SEND_NORM_TX=0"));
}
