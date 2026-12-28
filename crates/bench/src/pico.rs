//! Talks to a Pico running MicroPython over USB serial: sends it `firmware/player.py` and
//! then patterns to play.

use crate::signal::{Pattern, CLOCK_HZ};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::io::{ErrorKind, Read, Write};
use std::time::{Duration, Instant};

const PLAYER: &str = include_str!("../firmware/player.py");
const PLAYER_VERSION: u32 = 1;
/// USB vendor and product id of a Pico running MicroPython.
const MICROPYTHON_USB: (u16, u16) = (0x2E8A, 0x0005);
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// Bytes of a pattern per line (4/3 of that in base64).
const CHUNK: usize = 1536;

/// Any byte stream whose reads give up after a short while, such as a serial port.
pub trait Port: Read + Write + Send {}
impl<T: Read + Write + Send> Port for T {}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Info {
    pub version: u32,
    pub board: String,
    pub micropython: String,
    pub id: String,
    pub clock: u64,
    /// Longest pattern, in words.
    pub words: usize,
}

pub struct Pico {
    port: Box<dyn Port>,
    received: Vec<u8>,
    pub name: String,
    pub info: Info,
    /// CRC of the pattern the Pico holds.
    loaded: Option<u32>,
}

/// Serial ports with a MicroPython board, by name.
pub fn find_ports() -> Result<Vec<String>> {
    let mut found: Vec<String> = serialport::available_ports()
        .context("could not list the serial ports")?
        .into_iter()
        .filter(|p| {
            matches!(&p.port_type, serialport::SerialPortType::UsbPort(usb)
                if (usb.vid, usb.pid) == MICROPYTHON_USB)
        })
        .map(|p| p.port_name)
        // macOS lists every port twice; opening the "tty" one waits for a carrier signal.
        .filter(|name| !name.starts_with("/dev/tty."))
        .collect();
    found.sort();
    Ok(found)
}

impl Pico {
    pub fn open(name: &str) -> Result<Self> {
        let mut port = serialport::new(name, 115_200)
            .timeout(Duration::from_millis(50))
            .open()
            .with_context(|| format!("could not open {name} (is another program, such as Thonny, using it?)"))?;
        port.write_data_terminal_ready(true).ok();
        Self::start(Box::new(port), name).with_context(|| format!("no working MicroPython Pico on {name}"))
    }

    /// Interrupt whatever runs, and start the player.
    pub fn start(port: Box<dyn Port>, name: &str) -> Result<Self> {
        let info = Info { version: 0, board: String::new(), micropython: String::new(), id: String::new(), clock: 0, words: 0 };
        let mut pico = Self { port, received: Vec::new(), name: name.to_string(), info, loaded: None };
        // Ctrl+C twice, then Ctrl+A for the raw REPL, which takes a whole program.
        pico.send(b"\r\x03\x03")?;
        std::thread::sleep(Duration::from_millis(200));
        pico.send(b"\r\x01")?;
        pico.wait_for("raw REPL; CTRL-B to exit\r\n>", REPLY_TIMEOUT)
            .context("MicroPython did not answer. Is the MicroPython UF2 installed on this Pico?")?;
        // Ctrl+D without a program restarts MicroPython, which frees the memory of whatever ran
        // before (the prompt comes back).
        pico.send(b"\x04")?;
        pico.wait_for("raw REPL; CTRL-B to exit\r\n>", REPLY_TIMEOUT)?;
        for piece in PLAYER.as_bytes().chunks(256) {
            pico.send(piece)?;
            std::thread::sleep(Duration::from_millis(5));
        }
        pico.send(b"\x04")?;
        pico.wait_for("OK", REPLY_TIMEOUT)?;
        pico.info = serde_json::from_value(pico.command("hello")?).context("unexpected answer to hello")?;
        ensure!(pico.info.version == PLAYER_VERSION, "player version {}", pico.info.version);
        ensure!(
            pico.info.clock == CLOCK_HZ as u64,
            "the Pico runs at {} Hz instead of {CLOCK_HZ} Hz", pico.info.clock
        );
        Ok(pico)
    }

    fn send(&mut self, bytes: &[u8]) -> Result<()> {
        self.port.write_all(bytes)?;
        self.port.flush()?;
        Ok(())
    }

    /// Everything received up to and including `end`.
    fn wait_for(&mut self, end: &str, timeout: Duration) -> Result<String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(at) = self.received.windows(end.len()).position(|w| w == end.as_bytes()) {
                let rest = self.received.split_off(at + end.len());
                let text = std::mem::replace(&mut self.received, rest);
                return Ok(String::from_utf8_lossy(&text).into_owned());
            }
            if Instant::now() > deadline {
                bail!(
                    "no answer from the Pico on {}; last received: {:?}", self.name,
                    String::from_utf8_lossy(&self.received[self.received.len().saturating_sub(400)..])
                );
            }
            let mut buffer = [0u8; 1024];
            match self.port.read(&mut buffer) {
                Ok(0) => std::thread::sleep(Duration::from_millis(2)),
                Ok(n) => self.received.extend_from_slice(&buffer[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e).context(format!("lost the connection to the Pico on {}", self.name)),
            }
        }
    }

    fn command(&mut self, line: &str) -> Result<Value> {
        self.send(line.as_bytes())?;
        self.send(b"\n")?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let reply = self.wait_for("\n", left)?;
            let reply = reply.trim();
            if let Some(json) = reply.strip_prefix("@ok ") {
                return serde_json::from_str(json).with_context(|| format!("odd answer {reply:?}"));
            }
            if let Some(error) = reply.strip_prefix("@err ") {
                let what = line.split(' ').next().unwrap_or(line);
                return Err(anyhow!("the Pico on {} refused '{what}': {error}", self.name));
            }
            // Anything else is left over from before, or a traceback worth showing.
            if reply.contains("Traceback") {
                let rest = self.wait_for("\x04", Duration::from_millis(500)).unwrap_or_default();
                bail!("the player on {} crashed: {rest}", self.name);
            }
        }
    }

    /// Send `pattern` and drive GP0..GP<`pins`-1> at its first levels.
    pub fn arm(&mut self, pattern: &Pattern, pins: usize) -> Result<()> {
        let bytes: Vec<u8> = pattern.words().iter().flat_map(|w| w.to_le_bytes()).collect();
        let crc = crc32(&bytes);
        if self.loaded != Some(crc) {
            let words = bytes.len() / 4;
            ensure!(
                words <= self.info.words,
                "the pattern has {words} steps; this Pico holds {}", self.info.words
            );
            self.loaded = None;
            self.command(&format!("load {words} {crc}"))?;
            for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
                self.command(&format!("data {} {}", i * CHUNK, base64(chunk)))?;
            }
            self.loaded = Some(crc);
        }
        self.command(&format!("arm {pins}")).map(drop)
    }

    /// Play the armed pattern `repeats` times (`None`: until stopped).
    pub fn play(&mut self, repeats: Option<u64>) -> Result<()> {
        self.command(&format!("play {}", repeats.unwrap_or(0))).map(drop)
    }

    /// Switch all pins off.
    pub fn stop(&mut self) -> Result<()> {
        self.command("stop").map(drop)
    }

    /// Tell the Pico that somebody is still there: it switches its pins off after 15 s
    /// without a command.
    pub fn ping(&mut self) -> Result<()> {
        self.command("ping").map(drop)
    }

    /// Whether the PIO ran out of data since the pattern started, i.e. the signal was not the
    /// one asked for.
    pub fn starved(&mut self) -> Result<bool> {
        let status = self.command("status")?;
        ensure!(status["on"] == true, "the Pico on {} stopped by itself", self.name);
        Ok(status["starved"] == true)
    }

    /// Levels at GP0..GP15 with this Pico's outputs off.
    pub fn levels(&mut self) -> Result<u16> {
        self.command("levels")?.as_u64().map(|v| v as u16).context("odd answer to levels")
    }
}

impl Drop for Pico {
    fn drop(&mut self) {
        // Ctrl+C ends the player, which switches the pins off.
        let _ = self.send(b"\x03");
    }
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let n = group.iter().fold(0u32, |n, &b| n << 8 | u32::from(b)) << (8 * (3 - group.len()));
        for i in 0..4 {
            out.push(if i <= group.len() { DIGITS[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

/// The CRC-32 of zlib and `binascii.crc32`.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, &b| {
        (0..8).fold(crc ^ u32::from(b), |crc, _| if crc & 1 == 1 { crc >> 1 ^ 0xEDB8_8320 } else { crc >> 1 })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_and_base64_match_known_values() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        for (bytes, text) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(bytes.as_bytes()), text);
        }
    }
}
