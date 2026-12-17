/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

//! Browser audio: a private PulseAudio daemon with a null sink is the
//! browser's sound card; its monitor is captured with `parec`, encoded as
//! Opus and sent live to the viewers.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use facet_proto::{frame, AUDIO_CHANNELS, AUDIO_FRAME, AUDIO_RATE, KIND_AUDIO};

use crate::hub::Shared;

/// Packets of silence sent after sound stops (lets the decoder fade out)
/// before the stream goes quiet.
const SILENT_TAIL: u32 = 10;

pub struct Audio {
    /// `PULSE_SERVER` value for the browser.
    pub server: String,
}

/// Starts PulseAudio and the capture thread, or returns `None` (with a
/// message) when PulseAudio is not installed.
pub fn start(dir: &Path, shared: Arc<Shared>) -> Option<Audio> {
    if Command::new("pulseaudio").arg("--version").stdout(Stdio::null()).status().is_err() {
        eprintln!("facet-server: pulseaudio not found; the browser has no sound (apt install pulseaudio pulseaudio-utils)");
        return None;
    }
    std::fs::create_dir_all(dir).ok()?;
    let sock = dir.join("pulse.sock");
    let script = dir.join("facet.pa");
    std::fs::write(
        &script,
        format!(
            "load-module module-native-protocol-unix socket={} auth-anonymous=1\n\
             load-module module-null-sink sink_name=facet rate={AUDIO_RATE} channels={AUDIO_CHANNELS} \
             sink_properties=device.description=Speakers\n\
             set-default-sink facet\n",
            sock.display()
        ),
    )
    .ok()?;
    let server = format!("unix:{}", sock.display());
    let dir = dir.to_path_buf();
    let srv = server.clone();
    thread::Builder::new()
        .name("audio".into())
        .spawn(move || supervise(dir, script, srv, shared))
        .ok()?;
    Some(Audio { server })
}

fn spawn_daemon(dir: &Path, script: &Path) -> std::io::Result<Child> {
    let _ = std::fs::remove_file(dir.join("pulse.sock"));
    crate::die_with_server(&mut Command::new("pulseaudio"))
        .args(["-n", "--daemonize=no", "--exit-idle-time=-1", "--disallow-exit", "--system=false"])
        .args(["--log-target=stderr", "--log-level=error"])
        .arg("-F")
        .arg(script)
        .env("HOME", dir)
        .env("XDG_RUNTIME_DIR", dir)
        .env_remove("PULSE_SERVER")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
}

/// Keeps the daemon and the capture running, restarting either if it dies.
fn supervise(dir: PathBuf, script: PathBuf, server: String, shared: Arc<Shared>) {
    let mut delay = Duration::from_secs(1);
    while !shared.closed() {
        let started = Instant::now();
        match spawn_daemon(&dir, &script) {
            Ok(mut daemon) => {
                // The socket appears once the daemon is ready.
                for _ in 0..50 {
                    if dir.join("pulse.sock").exists() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
                if crate::workspace::enabled() {
                    // Gecko needs an output clock. Never record this profile-wide sink.
                    while !shared.closed() && matches!(daemon.try_wait(), Ok(None)) {
                        thread::sleep(Duration::from_millis(250));
                    }
                } else if let Err(e) = capture(&server, &shared) {
                    eprintln!("facet-server: audio capture: {e}");
                }
                let _ = daemon.kill();
                let _ = daemon.wait();
            }
            Err(e) => eprintln!("facet-server: cannot start pulseaudio: {e}"),
        }
        if started.elapsed() > Duration::from_secs(60) {
            delay = Duration::from_secs(1);
        }
        if shared.closed() {
            break;
        }
        thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_secs(60));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn capture(server: &str, shared: &Shared) -> std::io::Result<()> {
    let mut parec = crate::die_with_server(&mut Command::new("parec"))
        .args(["-d", "facet.monitor", "--format=s16le", "--latency-msec=20"])
        .arg(format!("--rate={AUDIO_RATE}"))
        .arg(format!("--channels={AUDIO_CHANNELS}"))
        .env("PULSE_SERVER", server)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut out = parec.stdout.take().unwrap();
    let mut enc = opus::Encoder::new(AUDIO_RATE, opus::Channels::Stereo, opus::Application::Audio)
        .map_err(|e| std::io::Error::other(format!("opus: {e}")))?;
    // 96 kbps stereo + in-band FEC: transparent quality with 25% less cross-border
    // bandwidth and built-in packet-loss resilience.
    let _ = enc.set_bitrate(opus::Bitrate::Bits(96_000));
    let _ = enc.set_inband_fec(true);
    let _ = enc.set_packet_loss_perc(5);
    let mut bytes = vec![0u8; AUDIO_FRAME * AUDIO_CHANNELS * 2];
    let mut pcm = vec![0i16; AUDIO_FRAME * AUDIO_CHANNELS];
    let mut packet = vec![0u8; 4000];
    let mut silent = SILENT_TAIL;
    eprintln!("facet-server: audio capture running");
    let result = loop {
        if shared.closed() {
            break Ok(());
        }
        if let Err(e) = out.read_exact(&mut bytes) {
            break Err(e);
        }
        for (s, b) in pcm.iter_mut().zip(bytes.chunks_exact(2)) {
            *s = i16::from_le_bytes([b[0], b[1]]);
        }
        if pcm.iter().all(|&s| s.unsigned_abs() < 2) {
            if silent >= SILENT_TAIL {
                continue;
            }
            silent += 1;
        } else {
            silent = 0;
        }
        match enc.encode(&pcm, &mut packet) {
            Ok(n) => shared.broadcast(Arc::new(frame(KIND_AUDIO, &packet[..n])), true),
            Err(e) => break Err(std::io::Error::other(format!("opus encode: {e}"))),
        }
    };
    let _ = parec.kill();
    let _ = parec.wait();
    result
}
