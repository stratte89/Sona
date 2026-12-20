//! The sound server, spoken to directly: which applications are playing, which sink our
//! own call plays into, and a capture of one application's audio on its own.
//!
//! Linux desktops run PulseAudio or PipeWire, and PipeWire answers the PulseAudio
//! protocol too (`pipewire-pulse`), so this one protocol reaches both. The
//! [`pulseaudio`] crate is a pure-Rust implementation of it, already in the tree as
//! cpal's Pulse host. Its high-level client can neither list what is playing nor wait
//! with a bound, so the socket, the handshake and the handful of commands needed are
//! done here.
//!
//! ## One application's audio
//!
//! A record stream can be attached to a single *sink input* — one application stream,
//! before it reaches the mix — with the `direct_on_input` field of
//! `CreateRecordStream`. It is what a volume-control applet draws its per-application
//! meters from. A share built from those carries exactly the applications that were
//! chosen, and the call's own playout is not in it to begin with: there is no echo to
//! cancel because the far end's voice was never captured.
//!
//! Two things about that command are not guessable, and the first is a privacy fault if
//! it is got wrong:
//!
//! * **The stream must not be movable** (`no_move`, PulseAudio's `DONT_MOVE`). A
//!   capture is a stream like any other, and a session manager's job is to keep streams
//!   connected to *something*. Measured on PipeWire 1.0.5 / WirePlumber 0.4.17 with a
//!   440 Hz application and an 880 Hz microphone: when the application exits, a movable
//!   capture of it is re-linked to the **default source** within 20 ms and carries on
//!   delivering — the microphone, sent to the far end labelled as that application's
//!   audio. A capture created against an index that no longer exists gets the same
//!   treatment from its first sample. With `no_move` the first is killed
//!   (`RecordStreamKilled`) and the second refused, both within a few milliseconds.
//!   [`Tap`] treats every remaining sign of a move as fatal as well, because this must
//!   not depend on one flag being honoured by every session manager there is.
//! * **Name the fragment size.** Left at "server decides" (`u32::MAX`), PipeWire's
//!   pulse server decides two seconds: the stream is created at once and the first
//!   audio arrives 1.98 s later, in 340 ms lumps. Asked for 20 ms it delivers every
//!   20 ms from the first 50. The same default is what put two seconds into the
//!   whole-machine capture (see [`super::super::sysaudio`]).
//!
//! No source is named: with `direct_on_input` set the server works the monitor out for
//! itself, which is also what `parec --monitor-stream` relies on.
//!
//! Nothing here is required for a share to work. Every failure is reported upward and
//! the caller either falls back or says so in the UI.

use std::ffi::CString;
use std::io::{BufReader, Read};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use pulseaudio::protocol;

use super::mix::{Feed, Mixer};

/// Bound on any single exchange. A command whose reply never comes must fail rather than
/// park the caller's thread — every caller has something better to do than hang.
const SETUP_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a capture's read waits before looking at its stop flag again.
const POLL: Duration = Duration::from_millis(200);
/// A packet that has started arriving and then stalls this long means the server is gone.
const STALL: Duration = Duration::from_secs(5);
/// Larger than anything the server sends as one message; a length past it is a
/// desynchronised stream, not a message.
const MAX_MESSAGE: u32 = 16 * 1024 * 1024;

/// A live connection: one writer, and **one** reader for its whole life.
///
/// One reader is not tidiness. A `BufReader` reads ahead, so building a fresh one per
/// exchange lets it swallow bytes belonging to the *next* reply and then drop them — the
/// following read then blocks forever waiting for a message already consumed. That is
/// exactly what happened here once, and it looked like the server ignoring us.
struct Conn {
    w: UnixStream,
    r: BufReader<UnixStream>,
    version: u16,
    seq: u32,
    /// A record stream on this connection was killed or moved while a reply to
    /// something else was being waited for. Whoever owns that stream must not use it.
    stream_lost: bool,
}

/// One message off the wire, whole: its descriptor and its payload.
struct Packet {
    desc: protocol::Descriptor,
    head: [u8; protocol::DESCRIPTOR_SIZE],
    body: Vec<u8>,
}

impl Packet {
    /// The command tag and sequence number of a control message, or `None` for audio.
    ///
    /// Read by hand rather than through the crate's reader: that one consumes the
    /// stream as it parses, so a message it does not expect leaves the connection
    /// half-read. Here the whole message is already in memory and a surprise costs
    /// nothing. A tagstruct `u32` is the byte `L` followed by four big-endian bytes.
    fn control(&self) -> Option<(u32, u32)> {
        if self.desc.channel != u32::MAX {
            return None;
        }
        let word = |at: usize| {
            (self.body.get(at) == Some(&b'L'))
                .then(|| self.body.get(at + 1..at + 5))
                .flatten()
                .and_then(|b| b.try_into().ok())
                .map(u32::from_be_bytes)
        };
        Some((word(0)?, word(5)?))
    }
}

impl Conn {
    fn open(name: &str) -> Option<Conn> {
        let path = pulseaudio::socket_path_from_env()?;
        let cookie = pulseaudio::cookie_path_from_env().and_then(|p| std::fs::read(p).ok());
        let w = UnixStream::connect(path).ok()?;
        // Bounded from the very first exchange.
        w.set_read_timeout(Some(SETUP_TIMEOUT)).ok()?;
        w.set_write_timeout(Some(SETUP_TIMEOUT)).ok()?;
        let r = BufReader::new(w.try_clone().ok()?);
        let mut c = Conn {
            w,
            r,
            version: protocol::MAX_VERSION,
            seq: 0,
            stream_lost: false,
        };

        let auth: protocol::AuthReply =
            c.roundtrip(protocol::Command::Auth(protocol::AuthParams {
                version: protocol::MAX_VERSION,
                supports_shm: false,
                supports_memfd: false,
                cookie: cookie.unwrap_or_default(),
            }))?;
        c.version = protocol::MAX_VERSION.min(auth.version);

        let mut props = protocol::Props::new();
        props.set(
            protocol::Prop::ApplicationName,
            CString::new(name).ok()?.as_c_str(),
        );
        let _: protocol::SetClientNameReply =
            c.roundtrip(protocol::Command::SetClientName(props))?;
        Some(c)
    }

    /// Read one whole message. `Ok(None)` when `idle` is allowed and nothing had started
    /// arriving within the socket's timeout; once a message has started it is read to
    /// its end whatever the timeout says, because stopping halfway would leave every
    /// later message misaligned.
    fn packet(&mut self, idle: bool, stop: Option<&AtomicBool>) -> std::io::Result<Option<Packet>> {
        let mut head = [0u8; protocol::DESCRIPTOR_SIZE];
        if !self.fill(&mut head, idle, stop)? {
            return Ok(None);
        }
        let desc = protocol::read_descriptor(&mut &head[..])
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        if desc.length > MAX_MESSAGE {
            return Err(std::io::Error::other("message length out of range"));
        }
        let mut body = vec![0u8; desc.length as usize];
        self.fill(&mut body, false, stop)?;
        Ok(Some(Packet { desc, head, body }))
    }

    /// Fill `buf` completely. Returns `false` only when `idle` is set and not one byte
    /// had arrived by the first timeout.
    fn fill(
        &mut self,
        buf: &mut [u8],
        idle: bool,
        stop: Option<&AtomicBool>,
    ) -> std::io::Result<bool> {
        let started = Instant::now();
        let mut n = 0;
        while n < buf.len() {
            match self.r.read(&mut buf[n..]) {
                Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
                Ok(k) => n += k,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if n == 0 && idle {
                        return Ok(false);
                    }
                    if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                        return Err(std::io::ErrorKind::Interrupted.into());
                    }
                    // No `idle` means the caller is waiting for a reply and the
                    // socket's own timeout is the bound.
                    if (!idle && stop.is_none()) || started.elapsed() > STALL {
                        return Err(e);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// Send a command and return its reply, stepping over anything else the server
    /// says in between (stream events, subscription events, another stream's audio).
    fn roundtrip<T: protocol::CommandReply>(&mut self, cmd: protocol::Command) -> Option<T> {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        let tag = cmd.tag();
        protocol::write_command_message(&mut self.w, seq, &cmd, self.version).ok()?;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        while Instant::now() < deadline {
            let packet = match self.packet(false, None) {
                Ok(Some(p)) => p,
                Ok(None) => continue,
                Err(e) => {
                    crate::diag!("[media] app-audio: {tag:?} got no reply ({e})");
                    return None;
                }
            };
            let Some((kind, reply_to)) = packet.control() else {
                continue;
            };
            // Not what was asked, but not to be thrown away either: the server telling
            // us a capture has ended or been re-linked, in the middle of our asking
            // about something else.
            if kind == protocol::CommandTag::RecordStreamKilled as u32
                || kind == protocol::CommandTag::RecordStreamMoved as u32
            {
                self.stream_lost = true;
            }
            if reply_to != seq
                || (kind != protocol::CommandTag::Reply as u32
                    && kind != protocol::CommandTag::Error as u32)
            {
                continue;
            }
            let mut whole = packet.head.to_vec();
            whole.extend_from_slice(&packet.body);
            return match protocol::read_reply_message::<T>(&mut &whole[..], self.version) {
                Ok((_, reply)) => Some(reply),
                Err(e) => {
                    crate::diag!("[media] app-audio: {tag:?} was refused ({e})");
                    None
                }
            };
        }
        crate::diag!("[media] app-audio: {tag:?} got no reply in time");
        None
    }

    /// Like [`Conn::roundtrip`] for commands the server answers with a bare
    /// acknowledgement.
    fn ack(&mut self, cmd: protocol::Command) -> Option<()> {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        protocol::write_command_message(&mut self.w, seq, &cmd, self.version).ok()?;
        let deadline = Instant::now() + SETUP_TIMEOUT;
        while Instant::now() < deadline {
            let packet = self.packet(false, None).ok()??;
            match packet.control() {
                Some((kind, to)) if to == seq => {
                    return (kind == protocol::CommandTag::Reply as u32).then_some(());
                }
                _ => continue,
            }
        }
        None
    }
}

fn prop_str_of(props: &protocol::Props, key: protocol::Prop) -> String {
    props
        .get(key)
        .and_then(|v| std::str::from_utf8(v).ok())
        .map(|s| s.trim_end_matches('\0').to_string())
        .unwrap_or_default()
}

fn prop_u32_of(props: &protocol::Props, key: protocol::Prop) -> Option<u32> {
    prop_str_of(props, key).parse().ok()
}

/// One application stream on the sound server.
#[derive(Clone, Debug)]
pub(crate) struct Stream {
    pub index: u32,
    /// The sink it plays into.
    pub sink: u32,
    /// The process playing it, as the server was told. `None` when nobody said.
    pub pid: Option<u32>,
    /// `application.name` — "Firefox", "Spotify".
    pub app: String,
    /// `application.process.binary`.
    pub binary: String,
    /// `media.name` — a tab title, a file name, often just "Playback".
    pub media: String,
    /// Paused: the application holds the stream but nothing flows through it, so a
    /// capture of it rightly delivers nothing.
    pub corked: bool,
}

/// A program connected to the sound server, playing or not.
#[derive(Clone, Debug)]
pub(crate) struct Client {
    pub pid: Option<u32>,
    pub app: String,
}

/// Everything playing and everything connected, as of one moment.
#[derive(Clone, Debug, Default)]
pub(crate) struct Snapshot {
    pub streams: Vec<Stream>,
    pub clients: Vec<Client>,
    /// Clients holding one of the server's protocol slots (64 on both servers). On
    /// PipeWire only its pulse server's own (`client.api = "pipewire-pulse"`) — the
    /// session manager and native clients are listed too and hold none; on PulseAudio,
    /// which labels nobody, every one.
    pub slots_taken: usize,
}

/// A connection kept open for repeated [`Snapshot`]s.
pub(crate) struct Survey(Conn);

impl Survey {
    pub(crate) fn open() -> Option<Survey> {
        Conn::open("Sona").map(Survey)
    }

    /// `None` means the connection is no longer usable; open another.
    pub(crate) fn snapshot(&mut self) -> Option<Snapshot> {
        let c = &mut self.0;
        let clients =
            c.roundtrip::<protocol::ClientInfoList>(protocol::Command::GetClientInfoList)?;
        let inputs =
            c.roundtrip::<protocol::SinkInputInfoList>(protocol::Command::GetSinkInputInfoList)?;
        let streams = inputs
            .iter()
            .map(|i| {
                // A stream made through PipeWire's own API carries no process id; the
                // client that owns it does. A PulseAudio client's stream carries both.
                let owner = i
                    .client_index
                    .and_then(|ci| clients.iter().find(|c| c.index == ci));
                let from_owner = |key| owner.map(|o| prop_str_of(&o.props, key));
                let or_owner = |key| {
                    Some(prop_str_of(&i.props, key))
                        .filter(|s| !s.is_empty())
                        .or_else(|| from_owner(key))
                        .unwrap_or_default()
                };
                Stream {
                    index: i.index,
                    sink: i.sink_index,
                    pid: or_owner(protocol::Prop::ApplicationProcessId).parse().ok(),
                    app: or_owner(protocol::Prop::ApplicationName),
                    binary: or_owner(protocol::Prop::ApplicationProcessBinary),
                    media: prop_str_of(&i.props, protocol::Prop::MediaName),
                    corked: i.corked,
                }
            })
            .collect();
        let api = |c: &protocol::ClientInfo| c.props.get_bytes(c"client.api").map(|v| v.to_vec());
        let slots_taken = if clients.iter().any(|c| api(c).is_some()) {
            clients
                .iter()
                .filter(|c| api(c).is_some_and(|v| v.starts_with(b"pipewire-pulse")))
                .count()
        } else {
            clients.len()
        };
        let clients = clients
            .iter()
            .map(|c| Client {
                pid: prop_u32_of(&c.props, protocol::Prop::ApplicationProcessId),
                app: prop_str_of(&c.props, protocol::Prop::ApplicationName),
            })
            .collect();
        Some(Snapshot {
            streams,
            clients,
            slots_taken,
        })
    }
}

/// The process behind a stream that cpal's PulseAudio host plays, which the server
/// itself cannot name.
///
/// That host speaks the protocol through a pure-Rust client which never says what
/// process it is, and `pipewire-pulse` fills the gap with *its own* process id and
/// binary ("pipewire") — measured on PipeWire 1.0.5. The application name is all that
/// is left, and cpal makes it `cpal-pulseaudio-<pid>`. The call plays through that host
/// wherever ALSA's `default` does not reach the sound server, and a stream of ours that
/// is taken for someone else's is the far end's voice offered back to them as an app.
pub(crate) fn cpal_pid(app: &str) -> Option<u32> {
    app.strip_prefix("cpal-pulseaudio-")?.parse().ok()
}

/// Is a sound server reachable at all?
pub(crate) fn reachable() -> bool {
    pulseaudio::socket_path_from_env().is_some()
}

/// The sink our own playout is attached to, and the name of that sink's monitor source.
///
/// The screen-share echo canceller needs the monitor of the sink the *call* plays into.
/// Picking that by name — the default sink, or the pinned output device — is a guess, and
/// when the guess is wrong the canceller is handed a reference for one signal and asked
/// to find it in another. There is no need to guess: the server knows which sink every
/// stream is attached to, so this asks it about ours.
pub fn our_monitor_source() -> Option<String> {
    let me = std::process::id();
    let mut c = Conn::open("Sona")?;
    let list =
        c.roundtrip::<protocol::SinkInputInfoList>(protocol::Command::GetSinkInputInfoList)?;

    // Match on more than the process id.
    //
    // The first version matched only `application.process.id` and quietly found nothing,
    // so the whole mechanism no-oped and the old guess was used without saying so. On this
    // desktop the call plays through cpal's ALSA host as the device literally named
    // "default", which reaches the server through the ALSA-to-PulseAudio plugin — and what
    // that plugin puts in the stream's properties is its business, not ours. The binary
    // name and the application name are two more ways to recognise our own audio, and if
    // none of them match, the list is printed rather than silently abandoned.
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()));
    let mine = |i: &protocol::SinkInputInfo| {
        if prop_u32_of(&i.props, protocol::Prop::ApplicationProcessId) == Some(me) {
            return true;
        }
        if cpal_pid(&prop_str_of(&i.props, protocol::Prop::ApplicationName)) == Some(me) {
            return true;
        }
        let binary = prop_str_of(&i.props, protocol::Prop::ApplicationProcessBinary);
        if let Some(exe) = exe.as_deref() {
            if !binary.is_empty() && binary == exe {
                return true;
            }
        }
        prop_str_of(&i.props, protocol::Prop::ApplicationName)
            .to_ascii_lowercase()
            .contains("sona")
    };

    let Some(sink) = list.iter().find(|i| mine(i)).map(|i| i.sink_index) else {
        crate::diag!(
            "[media] share-audio: none of the {} playing streams look like ours (pid {me}, exe {:?}) — falling back to picking a monitor by name",
            list.len(),
            exe
        );
        for i in list.iter() {
            crate::diag!(
                "[media]   stream #{} on sink {}: pid {:?} binary {:?} name {:?}",
                i.index,
                i.sink_index,
                prop_u32_of(&i.props, protocol::Prop::ApplicationProcessId),
                prop_str_of(&i.props, protocol::Prop::ApplicationProcessBinary),
                prop_str_of(&i.props, protocol::Prop::ApplicationName),
            );
        }
        return None;
    };
    let info: protocol::SinkInfo =
        c.roundtrip(protocol::Command::GetSinkInfo(protocol::GetSinkInfo {
            index: Some(sink),
            name: None,
        }))?;
    info.monitor_source_name.and_then(|n| n.into_string().ok())
}

/// A running capture of one application stream, feeding a [`Feed`].
///
/// Its own connection and its own thread: the reads block, and one stream's server-side
/// trouble should not be able to hold up another's audio. Not one connection for all of
/// a share's captures, which would spare the server's client slots (see
/// `linux::MOST_TAPS`): measured on PipeWire 1.0.5, five captures on one connection
/// arrived with the third to fifth in clumps up to 770 ms apart — the share's sound
/// for those applications broke up — where five connections, and twenty, delivered
/// every 22–72 ms.
pub(crate) struct Tap {
    stop: Arc<AtomicBool>,
    done: Arc<AtomicBool>,
    feed: Arc<Feed>,
    /// Packets of audio this capture has handed to its feed. A capture the server
    /// accepted and then never fed is not working, however it looks from here.
    delivered: Arc<AtomicU64>,
}

/// A connection made ahead of need, for the next capture: connecting, authenticating and
/// naming ourselves are three exchanges with the server that an application starting to
/// play mid-share would otherwise wait out — and lose the first milliseconds of its sound
/// meanwhile.
pub(crate) struct Spare(Conn);

impl Spare {
    pub(crate) fn open() -> Option<Spare> {
        Conn::open("Sona").map(Spare)
    }
}

/// Faults a test can switch on, to hold what happens around a sound server that
/// misbehaves without needing one that does.
#[cfg(test)]
pub(crate) mod inject {
    use std::sync::atomic::AtomicBool;

    /// Every capture is refused, as a server without `direct_on_input` would.
    pub(crate) static REFUSE: AtomicBool = AtomicBool::new(false);
    /// Every capture is accepted and then delivers nothing — attached, never linked.
    pub(crate) static DEAF: AtomicBool = AtomicBool::new(false);
    /// The call's own playout cannot be found among the server's streams.
    pub(crate) static HIDE_PLAYOUT: AtomicBool = AtomicBool::new(false);
    /// Only the capture of this one stream is refused (`u32::MAX`: none).
    pub(crate) static REFUSE_STREAM: std::sync::atomic::AtomicU32 =
        std::sync::atomic::AtomicU32::new(u32::MAX);

    /// Every fault off again, however the test that set them ends.
    pub(crate) struct Reset;

    impl Drop for Reset {
        fn drop(&mut self) {
            for f in [&REFUSE, &DEAF, &HIDE_PLAYOUT] {
                f.store(false, std::sync::atomic::Ordering::Relaxed);
            }
            REFUSE_STREAM.store(u32::MAX, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl Tap {
    /// Start capturing sink input `index` into a new feed of `mixer`, on `spare` if there
    /// is one. Returns once the server has accepted the stream, so a failure is known here
    /// rather than as silence later — and the mix gains a feed only for a capture that
    /// actually exists.
    pub(crate) fn open(index: u32, mixer: &Mixer, spare: Option<Spare>) -> Result<Tap, String> {
        #[cfg(test)]
        if inject::REFUSE.load(Ordering::Relaxed)
            || inject::REFUSE_STREAM.load(Ordering::Relaxed) == index
        {
            return Err("refused (injected by a test)".into());
        }
        let mut c = match spare {
            Some(Spare(c)) => c,
            None => Conn::open("Sona").ok_or("sound server unreachable")?,
        };
        let frame_bytes = (client_core::media::SCREEN_AUDIO_SAMPLES * 2) as u32;
        let reply: protocol::CreateRecordStreamReply = c
            .roundtrip(protocol::Command::CreateRecordStream(
                protocol::RecordStreamParams {
                    // The format the share is encoded from, so the server does the one
                    // conversion and nothing downstream has to.
                    sample_spec: protocol::SampleSpec {
                        format: protocol::SampleFormat::S16Le,
                        channels: 2,
                        sample_rate: client_core::call::SAMPLE_RATE,
                    },
                    channel_map: protocol::ChannelMap::stereo(),
                    // No source named: see the module docs.
                    buffer_attr: protocol::stream::BufferAttr {
                        max_length: u32::MAX,
                        target_length: u32::MAX,
                        pre_buffering: u32::MAX,
                        minimum_request_length: u32::MAX,
                        // 20 ms. Not "server decides": see the module docs.
                        fragment_size: frame_bytes,
                    },
                    flags: protocol::stream::StreamFlags {
                        // Never to be re-linked to anything else. This is what keeps a
                        // microphone out of the share: see the module docs.
                        no_move: true,
                        // Without this a real PulseAudio treats the fragment size as a
                        // hint about the client buffer only and keeps its own latency.
                        adjust_latency: true,
                        ..Default::default()
                    },
                    direct_on_input_index: Some(index),
                    props: {
                        let mut p = protocol::Props::new();
                        p.set(protocol::Prop::MediaName, c"Screen share audio");
                        p.set(protocol::Prop::ApplicationName, c"Sona");
                        // The same instruction in the session manager's own words, for
                        // one that reads these and not the flag.
                        p.set_bytes(c"node.dont-reconnect", *b"true\0");
                        p.set_bytes(c"node.dont-fallback", *b"true\0");
                        p
                    },
                    ..Default::default()
                },
            ))
            .ok_or("the sound server refused the capture")?;
        // What it was actually attached to. A capture of an application reports the
        // monitor of the sink that application plays into; anything else is a capture
        // of something that was not asked for.
        let source = reply
            .sink_name
            .as_ref()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !source.ends_with(".monitor") {
            let _ = protocol::write_command_message(
                &mut c.w,
                u32::MAX,
                &protocol::Command::DeleteRecordStream(reply.channel),
                c.version,
            );
            return Err(format!(
                "the sound server attached the capture to {source:?}, which is not the application"
            ));
        }
        // And the stream it was asked for must still be there. Stream indices are never
        // reused, so one that exists now existed when the capture was made.
        let Some(input) =
            c.roundtrip::<protocol::SinkInputInfo>(protocol::Command::GetSinkInputInfo(index))
        else {
            return Err("the application stopped playing before it could be captured".into());
        };
        // Not just *a* monitor: the monitor of the sink that application plays into. A
        // server that ignored `direct_on_input` would attach the capture to the default
        // source, and where that is a monitor — some people set it so — this would be
        // the whole sink, our own playout and the far end's voice in it, with no
        // canceller behind this route. An application that moved sinks in the moment
        // between the two questions is refused once and captured on the next pass.
        let monitor = c
            .roundtrip::<protocol::SinkInfo>(protocol::Command::GetSinkInfo(
                protocol::GetSinkInfo {
                    index: Some(input.sink_index),
                    name: None,
                },
            ))
            .and_then(|i| i.monitor_source_name)
            .map(|n| n.to_string_lossy().into_owned());
        if monitor.as_deref() != Some(source.as_str()) {
            let _ = protocol::write_command_message(
                &mut c.w,
                u32::MAX,
                &protocol::Command::DeleteRecordStream(reply.channel),
                c.version,
            );
            return Err(format!(
                "the sound server attached the capture to {source:?}, not to the monitor of the application's sink ({monitor:?})"
            ));
        }
        // The check above reads past everything else on the connection; if the server
        // killed or moved the capture in that moment, this is where it is noticed.
        if c.stream_lost {
            return Err("the sound server took the capture away as it was being made".into());
        }
        if reply.sample_spec.format != protocol::SampleFormat::S16Le
            || reply.sample_spec.channels != 2
            || reply.sample_spec.sample_rate != client_core::call::SAMPLE_RATE
        {
            return Err(format!(
                "the sound server would not convert to 48 kHz stereo (offered {:?})",
                reply.sample_spec
            ));
        }
        c.w.set_read_timeout(Some(POLL))
            .map_err(|e| e.to_string())?;

        let feed = mixer.add();
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let delivered = Arc::new(AtomicU64::new(0));
        let (t_stop, t_done, t_feed) = (stop.clone(), done.clone(), feed.clone());
        let t_delivered = delivered.clone();
        let channel = reply.channel;
        std::thread::Builder::new()
            .name("sona-apptap".into())
            .spawn(move || {
                let mut carry = Vec::<u8>::new();
                let mut pcm = Vec::<i16>::new();
                while !t_stop.load(Ordering::Relaxed) {
                    let packet = match c.packet(true, Some(&t_stop)) {
                        Ok(Some(p)) => p,
                        Ok(None) => continue, // the application is not making a sound
                        Err(_) => break,
                    };
                    if let Some((kind, _)) = packet.control() {
                        // The stream it was attached to ended, and took this with it.
                        if kind == protocol::CommandTag::RecordStreamKilled as u32 {
                            break;
                        }
                        // Moved: from here on this is a capture of something else —
                        // on a desktop that means the microphone. Stop, and take back
                        // whatever has not been sent yet, since a server that moves a
                        // stream it was told not to cannot be trusted to have said so
                        // before the first sample from the new source.
                        if kind == protocol::CommandTag::RecordStreamMoved as u32 {
                            crate::diag!(
                                "[media] app-audio: the sound server moved a capture off its application — dropped, nothing from the new source is sent"
                            );
                            t_feed.purge();
                            break;
                        }
                        continue;
                    }
                    if packet.desc.channel != channel {
                        continue;
                    }
                    #[cfg(test)]
                    if inject::DEAF.load(Ordering::Relaxed) {
                        continue;
                    }
                    t_delivered.fetch_add(1, Ordering::Relaxed);
                    // Four bytes to a stereo sample pair. The server sends whole frames,
                    // but nothing says it must, and a pair split across two packets
                    // would otherwise shift every byte after it.
                    carry.extend_from_slice(&packet.body);
                    let whole = carry.len() - carry.len() % 4;
                    pcm.clear();
                    pcm.extend(
                        carry[..whole]
                            .chunks_exact(2)
                            .map(|b| i16::from_le_bytes([b[0], b[1]])),
                    );
                    carry.drain(..whole);
                    t_feed.push(&pcm);
                }
                // Best effort: the socket closing tears the stream down anyway, but
                // asking means the server does not have to notice a dead peer first.
                let _ = protocol::write_command_message(
                    &mut c.w,
                    u32::MAX,
                    &protocol::Command::DeleteRecordStream(channel),
                    c.version,
                );
                t_feed.close();
                t_done.store(true, Ordering::Relaxed);
            })
            .map_err(|e| {
                feed.close();
                e.to_string()
            })?;
        Ok(Tap {
            stop,
            done,
            feed,
            delivered,
        })
    }

    /// The capture thread has exited — the stream ended, or the server went away.
    pub(crate) fn ended(&self) -> bool {
        self.done.load(Ordering::Relaxed)
    }

    /// Packets of audio delivered so far.
    pub(crate) fn delivered(&self) -> u64 {
        self.delivered.load(Ordering::Relaxed)
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Out of the mix on the next frame, and with what it had not yet handed over:
        // a capture is dropped because it is no longer wanted or no longer trusted,
        // and in neither case should its last few frames still go out. (One that ends
        // by itself — the application stopped — closes its feed from the capture
        // thread instead, and plays out.)
        self.feed.purge();
    }
}

/// Calls `wake` whenever an application stream or a client appears or goes.
///
/// Without it a newly started stream is only noticed at the next periodic look, and the
/// first quarter second of every sound — or the whole of a short one — is not shared.
pub(crate) struct Watch {
    stop: Arc<AtomicBool>,
}

impl Watch {
    pub(crate) fn start(wake: impl Fn() + Send + 'static) -> Option<Watch> {
        let mut c = Conn::open("Sona")?;
        c.ack(protocol::Command::Subscribe(
            protocol::SubscriptionMask::SINK_INPUT | protocol::SubscriptionMask::CLIENT,
        ))?;
        c.w.set_read_timeout(Some(POLL)).ok()?;
        let stop = Arc::new(AtomicBool::new(false));
        let t_stop = stop.clone();
        std::thread::Builder::new()
            .name("sona-appwatch".into())
            .spawn(move || {
                while !t_stop.load(Ordering::Relaxed) {
                    match c.packet(true, Some(&t_stop)) {
                        Ok(Some(p)) => {
                            if p.control().is_some_and(|(kind, _)| {
                                kind == protocol::CommandTag::SubscribeEvent as u32
                            }) {
                                wake();
                            }
                        }
                        Ok(None) => {}
                        Err(_) => break,
                    }
                }
            })
            .ok()?;
        Some(Watch { stop })
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
#[path = "pulse_tests.rs"]
mod tests;
