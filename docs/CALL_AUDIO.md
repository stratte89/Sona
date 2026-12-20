# Call audio, and the echo cancellers

How voice and screen-share audio move through the desktop client, and — mostly — the
traps that have already cost releases. Written after one of them cost two days and six.

There are **two** cancellers, for two different echoes, and they share nothing but the
reference signal:

| | Screen-share audio (`aec/`) | Microphone (`audio/echo.rs`) |
|---|---|---|
| What comes back | the call's playout, inside the captured system mix | the call's playout, through a loudspeaker, a room and a microphone |
| The echo path | digital: one delay, one gain | acoustic: tens of ms of reflections, changes when someone moves |
| Method | exact subtraction, nothing attenuated | WebRTC AEC3 (adaptive filter + double-talk detection + residual suppression) |
| Fails as | pass-through — peer hears themselves in the share | pass-through — peer hears themselves when you talk on speakers |

Most of this document is about the first. The second has its own section near the end.

## The path

```
                    engine (20 ms frames, 48 kHz mono i16)
                      │  write_frame                        read_frame  ▲
                      ▼                                                 │
   ┌──────────────────────────────┐              ┌──────────────────────┴───────┐
   │ play ring   (FrameRing, 6)   │              │ cap ring   (FrameRing, 6)    │
   └──────────────┬───────────────┘              └──────────────▲───────────────┘
                  │  peer share audio ─→ aux ring               │  RNNoise
                  ▼                                             │
        playout callback  ──── mix ──── resample ──→ SOUND CARD ─┴─ mic capture callback
                  │
                  │ publishes the mix, pre-resampler, in the engine's own 48 kHz domain
                  ▼
            aec::Reference (ring)
                  │                                    ┌─────────────────────────┐
                  │  RefReader: one block per frame    │ system-audio capture    │
                  └───────────────────────────────────→│  (monitor / loopback)   │
                                 EchoSuppressor ◀───────┤  = the post-mix signal, │
                                        │               │  which contains OUR own │
                                        │               │  playout at full level  │
                                        ▼               └─────────────────────────┘
                              shared audio, echo removed ──→ peer
```

(The microphone side of that picture is `mic capture → AEC3 → RNNoise → cap ring`; the
AEC3 stage reads the same `aec::Reference`. See "The microphone's canceller" below.)

Sharing "system audio" means capturing what the machine is playing, and that mix contains
the call's own playout — the peer's voice, at full level. Send it back untouched and the
peer hears themselves a few hundred milliseconds late. There is no *room* in that echo
path; it is a digital mix, so the echo is a plain delay and gain of a reference we already
have. `aec/` subtracts it rather than attenuating anything.

Android is structurally immune: `AudioPlaybackCapture` never captures
`USAGE_VOICE_COMMUNICATION` streams, which is what the Kotlin bridge plays the call into.
None of `aec/` is compiled there.

## The trap that cost two days

**Never open an audio stream with `BufferSize::Default` on the PulseAudio host.**

cpal turns `BufferSize::Default` into a PulseAudio `BufferAttr` with every field set to
`u32::MAX` — the protocol's "server, you decide". What PipeWire's pulse-server decides for
a record stream, asked by a client that expressed no latency preference, is **two
seconds**. That is the correct default for "record the monitor to a file". It is fatal for
an echo reference.

Measured through production code with white noise, on an idle machine:

| | before | after |
|---|---|---|
| loopback delay | **96 576 samples = 2012 ms** | **1536 = 32 ms** |
| correlation at that lag | r = 1.00000, gain 0.998 | unchanged |
| how much of the capture is our playout | 60 dB | unchanged |
| canceller | `NOT LOCKED`, 0 dB | `locked at 32 ms`, 47.8 dB, `reseat a0/b0` |
| captured frames traceable to the reference | 3 / 75 (all chance) | 74 / 75, 73 in order |

`aec::suppress::MAX_LAG_SAMPLES` is 512 ms. The echo was four times outside the range
being searched. The capture was a *flawless* digital copy the entire time.

**Windows never had it.** WASAPI loopback is an input stream opened on the *render*
endpoint, clocked by the same engine period as playout — there is nothing to negotiate and
no server to ask. That is exactly the split the field logs showed for six releases:
`locked at 219 ms, removed 14-25 dB` on Windows, `NOT LOCKED, 0 dB` on Linux, same build,
same call. It was read as "the DSP is worse on Linux". The two platforms were doing
entirely different things.

Guarded now by `capture_config` / `host_config` and two unit tests that run in CI. If one
of them fails because the call was tidied back to `cfg.into()`, read the doc comment
before changing it back.

## Why it survived six releases

**A delay past the end of the window you search does not read as a long delay. It reads as
noise** — indistinguishable from two unrelated signals, no matter how good the estimator
is. Every instrument pointed the wrong way:

- The suppressor searched 512 ms and reported `NOT LOCKED`, which is the *same code path*
  as "there is no echo here" — the healthy no-op. Locally the share sounds perfect. Only
  the peer hears the problem.
- The harness searched 1 s, then 2 s. The two-second sweep **missed by 576 samples**.
- The click test reported 321-443 ms and lost two clicks in five. Those were the
  *previous* round's clicks: a 600 ms gap plus a 1200 ms watch is a 1.8 s cycle, and a 2 s
  pipeline aliases straight into it. It corroborated a wrong answer with a plausible number.
- Correlation was computed with a band-limited probe (`Voice`, a one-pole lowpass at
  ~233 Hz). In a 4096-sample window that carries about twenty independent samples, so a
  search over thousands of lags returns r ≈ 0.3 *by chance* — which is what it returned,
  and it was read as a weak signal rather than no signal.

Four estimator rewrites went into that gap.

### Rules that follow

1. **Measure the delay with an unbounded search before touching `aec/`.** Not the
   estimator's search — an independent one, wide enough to be absurd.
2. **Check the inputs before the algorithm.** `audio::probe` counts every push, eviction,
   underrun and published reference sample on both paths. A reference that describes audio
   nobody played, or a capture with holes in it, fails exactly the way a bad estimator
   does. On this bug the counters came back perfect, which is what moved the search to the
   time base.
3. **Probe with white noise, not speech-shaped noise.** 960 white samples identify a
   position in the reference outright.
4. **A correlation number is meaningless without its chance level.** With `L` lag
   candidates and `N` *independent* samples, the max of pure noise is about
   `sqrt(2·ln L)/sqrt(N)`. Compute it before believing a peak.

## Dead ends — measured, do not retry

| Attempt | Result |
|---|---|
| Envelope cross-correlation | flat in the field; two loud busy signals correlate at every lag |
| GCC-PHAT (full whitening) | **worse than no whitening** — 17 220-sample error vs 2. A test in `aec/delay.rs` enforces this. The echo is a digital mix, not a room; whitening promotes bins carrying only the shared audio |
| Peak-dominance gating, two-strike jump guard | no gain |
| Widening `MAX_LAG` to 1 s | cost 1.9 dB, gained nothing — the delay was 2 s |
| Draining the capture queue to 2 frames | threw away 4/5 of the shared audio (far end heard stutter) *and* raced the reference reader ahead, destroying the alignment it was meant to protect. Shipped as 0.1.29; fixed in 0.1.30 |

## Sharing apps instead of the machine

Everything above exists because the *whole output device* is captured, and our own
playout is in it. The other way to get a share's audio is to never capture our own
playout in the first place: take applications one by one, upstream of the mix, where this
process is simply not one of them. `media_shell/appaudio/` does that, and nothing it
captures goes anywhere near `aec/`.

| "Share system audio" | Platform | What is captured | Canceller |
|---|---|---|---|
| on | Linux | **every other application stream on the call's sink, one by one** (one connection to the sound server); if the call's own playout cannot be found to leave out, the server refuses, or the captures deliver nothing: the monitor of the call's sink | none needed, until the monitor |
| on | Windows 11 (22000+) | **everything except this process**, one capture (process loopback, exclude mode); if refused or deaf: app by app, as below; if that fails: the output device | none needed, until the output device |
| on | Windows 10 2004+ (19041–21999) | **everything except this process, app by app**: one include-mode capture per application with an audio session, summed; if that fails: the output device | none needed, until the output device |
| on | older Windows | the output device (endpoint loopback) | `aec/`, as above |
| off | Linux, Windows 10 2004+ / 11 | exactly the apps ticked in the list | none needed |

The list is in the share picker and in the call settings, and can be changed mid-share.
An app that exits is unticked. One that cannot be captured stays listed, greyed, with the
reason. Sona itself is never offered. `SONA_SHARE_AUDIO=endpoint` forces the old path on
both platforms; `SONA_SHARE_AUDIO=byapp` forces app by app (on Windows never the single
exclude capture; on Linux it is the default anyway) and `SONA_SHARE_AUDIO=exclude` the
single exclude capture on Windows, even below Windows 11, with the output device — not
app by app — when it fails. Linux has no single capture of "everything but one client",
so there `exclude` means the same as `byapp`. Which way is in use is in the call settings
line on Windows and Linux ("share audio: …", with the reason when it fell back; read from
state already known, never by asking the sound server) and, with `--debug`, one log line
each time it changes.

**Linux** is one PulseAudio-protocol record stream per application stream
(`direct_on_input`) — the mechanism a volume applet draws its per-app meters from — so it
reaches PipeWire (through `pipewire-pulse`) and real PulseAudio alike, with no new
dependency. An *app* is a process: a browser with six tabs is one row, and a tab it opens
a minute later is picked up when the server announces the stream.

Each capture is a connection of its own, and **both servers accept 64 clients and refuse
the next — anybody's**. A thirty-stream share beside thirty players ran into exactly that
on the rig (its own last three captures refused; any other program opening a sound
stream meanwhile would have been). One connection for all of a share's captures was
tried and measured worse: on PipeWire 1.0.5 the third and later captures on a shared
connection arrived in clumps up to 770 ms apart, and those applications' sound broke up
in the share, where twenty separate connections delivered every 22–72 ms. So a share
holds at most 24 captures and opens none that would take the server past 48 of its 64
slots (counting only clients that hold one — on PipeWire those whose `client.api` is
`pipewire-pulse`); a desktop has about a dozen (11 on the machine this was written on).

**Linux, system audio.** "Share system audio" is every application stream on the sink the
call plays into, each captured on its own, ours left out — a one-way share as much as a
two-way one. The far end's voice (and their shared audio, when they share too) is not in
what is captured, so there is nothing to cancel. Until this round that was used only while
the far end's share was playing here, and a one-way share was the monitor and the
canceller; measured on a private PipeWire with production code
(`media_shell/twoway_test.rs`, 45 s scenes, a real voice at −22 dBFS while talking, my
programme at −16 dBFS):

| One-way share, my programme | output device + canceller: their voice removed / back vs my programme | app by app: what is left once my programme is taken out | the same with the far end silent (the floor) |
|---|---|---|---|
| loud music | 8.5 dB / −18.1 dB (replayed: locked 96 %, on the right delay 26 %, 6.1 dB) | −98.1 dBFS | −98.1 dBFS |
| loud speech | 10.4 dB / −16.5 dB | −98.6 dBFS | −98.6 dBFS |
| silence (an app playing zeros) | 18.2 dB (their voice back at −44 dBFS) | nothing at all (digital silence) | — |

With both ends sharing (their music at the default 50 %, at 100 %, and their share alone)
app by app also left −98.1 dBFS, the floor. The output device and its canceller are now
the fallback only, used when app by app cannot be: the call's own playout is not on the
server to be left out (waited out, see below), the server refuses every capture, or it
accepts them and **not one packet** arrives while an application it captures is running
(`linux.rs`, `Deafness`: four one-second checks; a route that has delivered anything is
never given up for silence), or more application streams are on the call's sink than a
share may hold captures for (a share with some applications missing is a broken share;
the monitor carries them all — measured with thirty: each at its level). The refusals
and deafness hold for the session, and a new or resumed call tries app by app again;
the playout and the crowding are looked at again every two seconds. **One** application
whose capture keeps failing (three attempts) is not the route failing: the share goes on
app by app with the others, the call settings line names it ("Spotify could not be
captured — tried again later"), and it is tried again after 10 s, then 20, 40 and every
60 s at most, until it is captured. Switching between system audio and ticked
applications starts every application afresh, so one that failed under system audio and
is then ticked is tried, and greyed with its reason if it fails again.
`SONA_SHARE_AUDIO=endpoint` forces the old path, which measures as it did (8.7–9.1 dB
removed, back at −18.3 to −18.7 dB). On a plain PulseAudio 16.1 (the distro's daemon, run
privately) the same: 8.4 dB / −18.0 dB on the output device, −98.1 dBFS — the floor —
app by app.

In the real app (two instances, each on its own private PipeWire as on two machines, the
sharer playing loud music, the far end talking into its microphone; what the far end
heard, recorded at its sink): on the output device the canceller logged `locked at 47 ms,
removed 0.9–1.6 dB`, and the far end's own voice correlated with what they heard at 0.078
against a chance level of 0.037; app by app, 0.038 against 0.039 — not there — with the
music arriving at 0.977.

What else differs from the output device, measured on the rig:

- **An application that starts mid-share** is captured when the server announces its
  stream (a spare connection is kept ready for it): the first sound reaches the share
  about 80 ms after the player starts, and of its very beginning 0–11 ms is lost on
  PipeWire (two runs, each with `paplay` at its default latency and at 10 ms and with
  `pw-play`; up to 21 ms before the spare connection), 0.4–1 ms on PulseAudio. The output
  device loses nothing.
- **Latency**: app by app is 7–21 ms later than the output device on PipeWire (three
  runs, a click every half second, phases read on the engine's clock) and 53 ms later on
  PulseAudio — the mixer primes 60 ms, the canceller path has its own queues. Audio that
  late against the picture is inside what is not noticed (audio behind video by less than
  about 125 ms).
- **Cost**: twenty streams on PipeWire, 6.6 % of a core in this process and 6.7 % in the
  server, against 6.0 % and 4.6 % for the output device. On PulseAudio a capture gets
  whatever slivers the sink renders, which on the rig (the call reaching it through cpal's
  PulseAudio host, the sink configured at 0.5 ms) was 4 400 packets a second per capture:
  about 1.7 % of a core per stream here and as much in the daemon.
- **Sound that is not an application stream on the call's sink is not in it**: a JACK
  client through pipewire-jack, a source wired into the sink by hand in a patchbay, an
  application on another sink. And Sona's own sounds are left out with the call — its
  webview's (a voice message played during the call, the notification ping), which the
  monitor used to carry.
- **A stream on the call's sink that re-plays the call** (an application recording the
  monitor of that sink and playing it back into the same sink — OBS's audio monitoring of
  "Desktop Audio" is one) brings the call back into the share, with no canceller behind
  it. As with Windows' virtual mixers, only the output device and its canceller are not
  fooled by that; `SONA_SHARE_AUDIO=endpoint` is the way to it.

What "system audio" covers is **the call's sink** — what the monitor carried — and not
every sink on the machine. Other sinks are left out on purpose: a stream that re-plays the
call's sink somewhere else carries our own playout — a loopback, a combined sink's legs,
an effects host or filter chain playing into the hardware — and the protocol does not say
which streams those are. Measured: a loopback of the call's sink's monitor onto a second
sink, carrying the far end's voice there, is not in the share (0.00), and neither is an
application on that second sink.

Leaving ourselves out has to be *positive*: a stream this very process plays must be on
the server, or nothing is captured at all. Two traps measured on PipeWire 1.0.5:

- **The server's process id is not always ours to trust.** A client that sends no
  `application.process.id` — cpal's PulseAudio host, which the call uses wherever ALSA's
  `default` does not reach the sound server — is given *pipewire-pulse's own* pid and
  binary (`pipewire`). Our playout was listed as `cpal-pulseaudio-<our pid>` and offered
  as an app to share. Any one sign now counts (`ours()`; `pulse::cpal_pid`).
- **Our playout is briefly absent on ordinary events.** Picking another output in Sona
  drops the playout before reopening it; a dropped call leg removes it for good while the
  old capture lingers. Absence is waited out, never latched: while it lasts nothing new is
  captured (captures already running, of other apps checked while ours was there, go
  on), and only if the call *keeps playing* — its reference advancing — with its stream
  unfindable for three seconds does the share fall back to the monitor and the canceller.
  That fallback is looked at again every two seconds and ends the moment the playout is
  found; a capture nobody is reading any more (unread for 200 ms) reports nothing; and
  every media session — a new call *and* a resumed one — starts with a clean slate
  (`appaudio/routing.rs`). A platform that refuses outright (every application's capture
  refused; Windows' exclude loopback refused or deaf) falls back for the rest of that
  session only.

A tap must also land on the monitor *of the sink its application plays into*, not merely
on some monitor: a server that ignored `direct_on_input` and attached it to the default
source, where that is a monitor, would hand over the whole sink — our playout in it, and
no canceller on this route.

**Windows** is WASAPI process loopback (`ActivateAudioInterfaceAsync` on
`VAD\Process_Loopback`): one process tree, or everything but one. No injection, no
driver. Documented from build 20348; present and working from 19041, which is the floor
OBS ships it on — for include mode. Exclude mode is relied on only from Windows 11
(Chromium gates all process loopback there), so below it "everything except us" is built
from include-mode captures, one per application. A system capture that stays silent while
other apps are audibly playing is abandoned — the single exclude capture for app by app,
app by app for the endpoint loopback — a share with a canceller behind it is a working
share, a silent one is not. Each of those is remembered for the session only
(`appaudio/routing.rs`).

**Windows, measured.** Nobody working on this has a Windows machine, so the `Windows`
workflow (`.github/workflows/windows.yml`) builds the crate natively on GitHub's Server
2022 (build 20348) and Server 2025 (26100) runners, installs a virtual output device
(Scream), and runs `appaudio/windows_*tests.rs`: separate player processes play tones,
and what each kind of capture actually got is measured. What that has shown:

- Up to 0.1.67 every activation freed its parameters twice — in the `windows` crate a
  `PROPVARIANT` frees a `VT_BLOB` when dropped — and Windows ended the process with
  STATUS_HEAP_CORRUPTION (0xc0000374) the moment a share captured an application, or on
  Windows 11 captured system audio. Reproduced on both runners; see `Request` in
  `appaudio/windows_capture.rs`.
- One application comes out at exactly the level it plays at (−12.0 dBFS in, −12.0 out,
  both channels); another application and this process are 120 dB and more below it.
  "Everything except this app" leaves out this process and its children by as much —
  but **not its grandchildren**, which come through at full level on both builds.
  WebView2 plays the page's audio from a grandchild, so on Windows 11 the app's own web
  audio is in a system-audio share. The call is not: it is rendered by this process.
- The engine converts to 48 kHz stereo 16-bit as asked and sends a 480-frame packet every
  10 ms — whether its target is playing, playing silence, has no audio at all, or has
  exited. No packet was flagged silent or discontinuous. A capture therefore never ends
  when its application does; `reconcile` notices from the process list, within a pass.
- Server 2022 refuses a second capture of a process tree already being captured
  (E_UNEXPECTED at `Initialize`); Server 2025 allows it. A dropped tap therefore waits
  for its thread, so an application unticked and ticked again is not refused.
- The output device's own loopback (what the share falls back to, through cpal) hears
  everything played on the device, this process included, at the level it was played —
  on Scream. On VB-CABLE it delivered nothing but zeros on both builds, while process
  loopback and the cable's own input side carried every tone: a quirk of that driver,
  which is why the workflow installs Scream.
- **App by app** (`appaudio/windows_union.rs`): an include-mode capture of a tree holds
  the process and its child at full level and its grandchild not at all (−147 dBFS) —
  one generation, like exclude mode — so the captures are chosen by
  `windows_procs.rs::capture_targets`: each process with a session, unless an ancestor
  one generation up is already captured (a launcher holds its game); nothing descended
  from this process at *any* depth, nothing whose tree contains it; parent links checked
  against start times, so a reused parent id cuts a family rather than joining one — for
  "is this ours". For "would capturing this hold us" the recorded ids are taken as they
  are: whatever process now holds the id of Sona's exited parent (its updater, after an
  update) is never captured, since to the engine its tree may well contain us (assumed,
  not measured).
  Measured: two players, a launcher and its game each at −12.0 dBFS (none doubled); this
  process, its child and its grandchild at −131 to −145. A player started mid-share is
  heard about 400 ms later (a pass over the process table and the sessions costs about
  3.3 ms, done every 250 ms). Captures are kept while their process lives, so a pause is
  not a teardown; one that cannot be opened is left out, said once and tried again every
  ten seconds (a refusal may have been passing); the route fails
  over only when deaf — see below.
- **Refresh below build 26100.** On Windows 10 and Windows 11 before 24H2 a process-loopback
  stream turns crackly after anything from ten minutes to hours and stays so until it is
  re-created (OBS issue 8064; fixed by Microsoft in 24H2 only). Every such capture is
  re-created before it is ten minutes old — once past eight, at the first 300 ms of
  quiet — staggered by process, into the same feed: the feed's cushion bridges the join
  (no empty engine read in 16 s with ten and eleven re-creations), and the 5–7.5 ms of
  the application's sound lost at each join are faded out and in (2 ms each) rather than
  left as a step. A capture opened into a new feed instead is first heard 80 ms later.
  `SONA_PROCLOOP_REFRESH_SECS`
  overrides the interval (0: never). A capture that died on its own is reported, never
  re-created into a feed the mix has already dropped; a re-creation that fails costs one
  fresh start, not the application. Whether the Microsoft bug itself reproduces on a
  runner was not tried.
- **Known limits of the process-based routes.** App by app has no Windows system sounds
  (they belong to no process); the single exclude capture on Windows 11 carries the
  app's own web audio (WebView2's grandchild, above). Process loopback delivers other
  applications' Communications-category streams (a voice app's call) as silence —
  measured on builds 20348 and 26100: a call-category tone at −12 dBFS came through an
  include capture of its player at −136 dBFS and the exclude capture at −140, while its
  session meter read 0.25, the same as an ordinary player's. Meanwhile the ordinary
  player came through at −30 dBFS instead of −12 — by all appearances Windows' default
  ducking of other sounds during a call, not checked further. A voice app's call is not
  in a share taken by process (whether the output device's loopback carries it was not
  measured). And any virtual mixer that re-plays the call from a process of its own —
  Voicemeeter, SteelSeries Sonar, Voicemod — brings the call back into a share that is
  built by process; only the output device with its canceller is not fooled by that.
- **The output device and its canceller**, the last tier (`media_shell/echo_windows_test.rs`,
  the workflow's `canceller` job: the call's real playout into Scream, VB-CABLE's input
  as the microphone, white-noise bursts). The delay from playout to the output device's
  loopback, searched over 0–3 s: 62 ms. The share canceller, forced onto that path: no
  lock for the first 1.4 s (the share sent 20 dB down meanwhile), then locked at 22 ms
  (the reference is published when playout takes a frame, about 40 ms after it is
  pushed) and removing 71.6 dB, on both builds. So on Windows the path is intact in this
  build; what a virtual card cannot say is anything about a real card's latency, or
  about whatever made a Windows 10 tester's far end hear themselves.
- **When a structural route is given up for silence** (`union::DeafCheck`). Only if it has
  *never* delivered anything audible this session while something it covers was audibly
  playing for four one-second checks in a row — the "activates, then delivers nothing"
  failure of unpatched Windows 10 2004/20H2. Once it has delivered sound it is proven, and
  silence alone never demotes it again; errors still do. App by app counts as playing
  only the applications its captures cover (or any, when it has none). Before this, any
  loud meter that the capture did not hear counted — which a voice app's call, or an
  application that failed to open, produces on a perfectly working capture, and the
  route it fell to is the output device, where the far end can hear themselves. Held to
  real captures: each route, once it had delivered a tone, stayed put for 12 s with only
  a call-category stream playing, and for 12 s with its captures made deaf while a
  covered application played; a route that never heard anything still went within 4.4 s.
  Left over: a share whose very first sound is one the route cannot hear, alone, for the
  whole four seconds, still demotes it — there is no public way to ask a session for its
  stream category, so a call cannot be told apart in advance.
- **Order and edges.** What is no longer wanted is closed before anything is opened —
  switching system audio on or off over a ticked application would otherwise open a
  second capture of the same tree, which build 20348 refuses (the application was then
  lost for the session) and 26100 allows (it was then sent twice). A new media session's
  captures wait for the previous session's to close. A capture that does not stop within
  a second is left behind rather than waited on, so the share can still move on. A
  process snapshot that fails is no information for that pass, not every application
  gone; the list of applications is then unavailable rather than offered unfiltered.
- Not measured anywhere: Windows 10. No hosted runner runs it.

### The microphone is one re-link away

A capture is a stream like any other, and a session manager's job is to keep streams
connected to *something*. Measured on PipeWire 1.0.5 / WirePlumber 0.4.17, with a 440 Hz
app being shared and an 880 Hz tone on the microphone:

- the shared app exits → its capture is re-linked to the **default source** within 20 ms
  and carries on delivering. The microphone, sent to the far end as "that app's audio".
- a capture created against a stream index that no longer exists gets the microphone
  from its first sample.

Both are closed by creating the stream **unmovable** (`no_move`, PulseAudio's
`DONT_MOVE`): the first is then killed (`RecordStreamKilled`) and the second refused,
each in a few milliseconds. That must not rest on one flag being honoured by every
session manager there is, so a capture also checks what the server says it was attached
to, checks the stream still exists, and treats any `RecordStreamMoved` as fatal —
discarding what it has not yet handed on. `appaudio/live_test.rs` holds all of it on a
real server.

Do not "simplify" the flag away, and do not leave the fragment size to the server either:
that is two seconds on PipeWire, the same default that put the echo outside the
canceller's search range.

## Both ends sharing

Until both people could share, a machine capturing its whole output was only ever
playing the far end's *voice*. Now it can be playing their shared music or game,
continuously. That audio is in the canceller's reference (the reference is the whole
playout mix), so a loop cannot run away; how well it is *removed* is another matter.

Measured on a private PipeWire with production code end to end
(`media_shell/twoway_test.rs`): my programme loop-built music at −16 dBFS, theirs the
same at the default 50 % (−28 dBFS in my mix), their voice a real recording at −22 dBFS
while talking; 75 s a scene, replayed frame by frame:

| Scene | locked | on the right delay | −20 dB floor after the first second | removed | their sound back, vs my programme (worst second) |
|---|---|---|---|---|---|
| they talk | 100 % | 89 % | never | 8.1 dB | −17.9 dB (−13.2) |
| they talk and share music | 100 % | 91 % | never | 6.2 dB | −14.0 dB (−4.8) |
| they only share music | 100 % | **45 %** | never | **2.8 dB** | −15.1 dB (−7.7) |

The floor is not what goes wrong: a lock, right or wrong, is kept, so after the first
second it never engages. The canceller is. The echo path is perfect — one delay, gain
0.9996, −39.6 dB left over a delay-and-gain fit — and with my programme taken out of the
same recording the canceller removes 38.6 dB; with white noise of the same level in its
place, 19.3. Against loud *music* it removes single digits, and with music on both sides
and nobody talking it spends half the time on a delay the echo is not at. That was
already true of the far end's voice in a one-way share; two-way made it continuous.
Hence app by app on Linux — first only while the far end's share played here, and since
v0.1.69 for every system-audio share ("Linux, system audio" above: the one-way numbers).
Live, app by app, their sound is gone: −55 dB in the first runs and −82 dB in the final
ones, each the floor of its own measurement — there is nothing of theirs in the capture to
find. Where app by app cannot be had (see the table) the endpoint loopback and the
canceller still stand in, with exactly this weakness.

**A capture that outlived the call.** If the call's playout stopped before the share
capture did — hanging up while sharing — every captured frame waited 60 ms for reference
that never came, frames kept arriving every 20 ms, and the capture loop never got back
to asking whether anyone still wanted it: one more live capture of the output device for
the life of the process after every such call (seen as doubled `sys.captured` and a
steady `sys.out_drop` in later calls). The wait now applies only while the reference is
advancing, and a pass handles at most a second of frames before the checks run again.
On both platforms: a Windows loopback keeps delivering while anything else plays.

## Shared audio on the way in

The peer's shared audio has its own receive path, and it is not voice's.

```
datagram ─→ open ─→ ShareAudioRx ─────────→ aux ring ─→ AuxPlayout ─┐
                     │ gap in the sequence?   (1.6 s)    own depth,  ├─→ mix ─→ SOUND CARD
                     └ conceal each lost      one frame held back    │
                       frame, then decode                voice ring ─→ Jitter ─┘
```

- **Lost packets are concealed in the engine**, in order, before the packet that did
  arrive is decoded (`client-core/src/media/sharerx.rs`). Shared audio is music-grade
  CELT, where Opus has no FEC to offer, so concealment is all there is — and without it a
  lost packet is 20 ms missing *and* a decoder fed the wrong predecessor. At most five in
  a row; a longer outage is the buffer's business.
- **Late packets are absorbed by depth** (`audio/aux_share.rs`). Automatic by default: 100 ms
  before it starts, an allowance that grows by half on each stall up to one second and
  comes back down a frame per clean ten seconds. Or the listener's choice — about 150 ms,
  half a second, a second — in the call settings, persisted, applied to a live share.
- **Running dry is a fade, never a hole.** One frame is always held back, so the last
  frame before a dry spell is known to be the last and is faded out; what resumes is faded
  in. A backlog is removed by cross-fading over it, counted as `playout.trim`.
- **A share that stops is not a stall.** Dry for more than three seconds means the peer
  stopped sharing, and teaches the buffer nothing.

**Voice cannot tell any of this exists.** The two queues are stepped on one clock and
decide separately; before, one `Jitter` was armed by whichever ring was deeper and both
were trimmed to the same depth. The test that states it:
`voice_plays_exactly_the_same_with_a_share_buffered_beside_it`.

Same codec, same concealment, same buffer, a simulated link with 5 % loss and stalls of up
to 300 ms, one minute of a 440 Hz share (`audio/aux_tests.rs`):

| | holes | sharpest corner |
|---|---|---|
| before | 165 | 10 495 |
| after, 500 ms buffer | 0 | 571 |
| a perfect link, for scale | 0 | 272 |

A receive buffer was enough on that link. If it ever is not, the next lever is on the
sending side (redundancy on the datagram path), and that has deliberately not been built.

## Group calls

Group share is on by default. The `SONA_GROUP_SHARE` environment variable switches it (`0` off, `1` on; on Android the system property `debug.sona.gshare`). With it off, a
group call is voice only and runs the voice-only engine
(`client-core/src/groupcall.rs`), exactly as before; with it on, the group media engine
(`client-core/src/media/group/`) carries the voices and the members' screen shares. Both play into the same mixer as a 1:1 call.

- **One share heard at a time.** A sharer sends its share's sound only with the full
  picture — to the members who have that share on their stage — and drops it for a viewer
  whose link is too slow for it, by the 1:1 rule. The receiving side lets through only the
  sound of the share on its own stage, into the one aux ring and its `AuxPlayout`, never
  two mixed: a share still arriving in full during the twenty seconds after it left the
  stage is not heard. Until the page has said which share is on the stage, whichever
  sharer's sound came first plays while it keeps coming.
- **The level is per sharer**, by member, for that call (50 % to start), not the one share
  level of a 1:1 call; the mixer's share gain is the level of whoever's sound is passing.
- **What a group share captures is the 1:1 share's source.** On Linux and Windows the
  app-by-app selection is bound to the group call's share switch as to a 1:1 call's, so
  whatever keeps the call's own playout out of a 1:1 share (above) keeps every member's
  voice out of a group share; on Android, playback capture never sees the call's
  `USAGE_VOICE_COMMUNICATION` stream. The sound is encoded once and sealed per viewer.
- **Voice.** Each member's voice is decoded per leg and mixed as in the voice-only engine
  (gain per member, then an `i32` sum, saturated), with one difference: a leg's jitter
  queue that has stood at least four frames deep at every tick for 200 ms gives one frame
  back, the two at the front played as one with a crossfade (never across a sudden change
  in level). A queue that keeps running dry — a link that stalls again and again, as Wi-Fi
  and mobile links do — keeps the depth its stalls need instead, until the link has been
  steady for ten seconds. The voice-only engine's queue keeps whatever depth it settles at, and a
  share makes bursts routine — every refused step up, keyframe or size change sends the
  sharer's voice to its viewers in a clump — so without the drain every viewer heard the
  sharer 120 ms later for the rest of the call. A member still on v0.1.69 has no drain,
  and keeps such a clump's delay until it updates. Giving a frame back plays 40 ms of
  audio in 20 ms: a brief speed-up.

## Listener-side volume

Three controls, all local — none of it reaches the wire, so the other side never learns
they were turned down or muted.

| Control | Range | Default | Lifetime | Applied |
|---|---|---|---|---|
| A person's voice | 0-200 % | 100 % | **saved per contact** | after decode, per leg |
| A screen share's audio | 0-200 % | **50 %** | that call only (per sharer in a group call) | in the playout mixer, on the aux ring |
| Mute (either) | — | off | that call only | as gain 0 |

**The percentage is not a multiplier.** `gain_factor` squares it, so the slider spreads
its numbers over twice the decibel range and the ends mean something:

```text
    0 %  →  silence          50 %  →  0.25x  (-12 dB)
   25 %  →  0.06x (-24 dB)  100 %  →  1.00x  (unchanged, exactly)
                            200 %  →  4.00x  (+12 dB)
```

A linear percentage is a poor volume control: loudness is roughly logarithmic, so a
linear slider does almost nothing across its top half and everything in a narrow band
near the bottom, and "200 %" is only +6 dB — much less than the word suggests. The
percentage stays the thing shown, stored and sent, because it is what a person reasons
about; `gain_factor` is the single place it becomes a number to multiply by, so voice
and shared audio cannot drift apart.

Voice is the one that persists, in `ContactPin::voice_gain` inside the encrypted history:
a voice that is too quiet is a property of somebody's microphone and room, not of one
call, and being made to fix it again on every call is the actual complaint. It applies to
group calls too — both group engines key gains by identity key, and the call seeds a
member's saved level as their leg connects.

Shared audio defaults to half deliberately. It is a whole desktop's output arriving next
to one person talking, and at unity it buries them.

Mute is kept *separate* from the level rather than being "level 0", so un-muting returns
to wherever the slider was instead of to the default.

Where each one is applied is not a free choice:

- **Per-peer voice must be scaled before the mix.** Both group engines sum legs into an
  `i32` and saturate; once summed there is no separating them again.
- **Share audio is scaled in the playout mixer**, on the aux contribution only — the
  voice path is summed into the same frame and must not move when someone turns a screen
  share down.
- **Gain is saturating, in `i32`.** A boosted loud frame reaches the rails, and wrapping
  there turns a peak into a full-scale sign flip: a click on every peak, which is much
  worse than clipping. `apply_gain` is exact at unity (bit-for-bit untouched, the common
  path) and at zero (silence, not "very quiet").
- **It is a percentage end to end** — slider, Tauri command, vault. An integer that reads
  the same everywhere cannot drift the way a rounded float would.

Note the interaction with this file's subject: turning a share down does **not** reduce
the echo the canceller has to remove. The reference is the mixer's output — every remote
voice after its own listener gain, the peer's share audio after the share's — which is
exactly what is played, so the two stay consistent; see the invariant below.

## Invariants

- **The playout mixer owns the reference timeline.** It publishes the mix *before* the
  device resampler, and publishes silence for any stretch the device pulled through with
  nothing to give it (underruns, the pre-fill cushion). Skip that and the reference drifts
  against the capture by exactly the length of every gap.
- **One publisher.** Concurrent sessions (a 1:1 leg plus a group leg, a reconnect
  overlapping its predecessor) each render their own playout stream; the newest `claim`s
  the ring and older ones go quiet. Interleaving two signals produces a reference matching
  neither.
- **Lockstep.** One reference block consumed per captured frame — that is what makes the
  delay a constant the suppressor can measure once and track. Frames the capture queue
  loses still happened, so their reference blocks are consumed too (counted in the cpal
  callback, at the point of loss).
- **Bursts are not drift.** A monitor source delivers several frames at once, so the
  reader overtakes the writer for a few milliseconds every burst. It waits, bounded,
  rather than declaring alignment lost — treating that as a re-seat threw away the per-bin
  echo path every time.
- **`reseat a<n>/b<n>` is directional and it matters.** *ahead* = playout stopped
  publishing; *behind* = capture frames were lost. Different faults, different fixes.
- **Rings drop the oldest, never the newest.** A queue shedding the newest stays
  permanently full of stale audio the moment the consumer falls behind once.
- **Every failure falls back to doing nothing.** With no alignment there is no estimate,
  and the analysis/synthesis pair is COLA-exact, so "doing nothing" is the input back
  `LATENCY` samples later. There is no bypass switch to click on — which is precisely why
  a total failure is silent, and why the diagnostic line exists.
- **A sound device that stops asking is reopened (Linux).** The ALSA plugin of a PipeWire
  desktop can lose a wake-up and never call back again, with no error: playout and capture
  both stop, and the call is deaf for the rest of its life (seen with pipewire-alsa 1.0.5,
  the one Ubuntu 24.04 ships; fixed upstream in 1.2). A call whose playout has had no
  callback, or whose microphone no frame, for 1.5 s reopens both streams — the same path a device
  switch takes — and says so in the log (`the sound device has not asked for audio in … ms`).
  A reopening that does not help is tried again after 2 s, doubling to 30 s, three times.
  On a healthy call it never fires; on Windows, macOS and Android it is not armed.

## When the echo is further away than anyone looked

The two-second buffer above is fixed and guarded by a unit test. The *class* of fault is
guarded separately, because the next instance will not be that enum: a sound card with a
deep render buffer, a Bluetooth endpoint, a driver nobody here has measured.

While the suppressor has no lock, `aec/wide.rs` looks **three seconds** back for the
echo, every two seconds, on a 6 kHz copy of the same two signals. If it finds the same
delay twice running and that delay is outside the suppressor's range, the reference
reader is moved back by the excess (`RefReader::shift_back`) so the echo lands inside the
range the suppressor does search — and the unchanged suppressor locks as it would on any
other machine. The log says so:

```text
[media] share-audio echo: found 2012 ms away — outside the 512 ms the canceller searches.
```

It needs two agreeing looks because a correlation maximum always exists, noise included.
It runs while unlocked — and also while *locked but removing nothing* with the far end
audible, because a lock on the wrong delay looks exactly like that, and a canceller that
is working has nothing to learn from it. It starts over whenever the reader is re-seated.
And it is the reason the reference ring is five seconds deep rather than one.

## Being sure and wrong

The estimator divides each candidate delay's correlation by the energy of the reference
window that delay read, so that a loud stretch cannot win on volume. That also handed
the prize to any window that was nearly *silent*: whatever little it correlated with
was divided by next to nothing. Speech is mostly such windows — gaps between words, a
far end that is muted or gated, the zeros playout writes when its queue runs dry — and
with a capture window that held little of the echo the estimator locked onto one with a
peak **eight times** its rival, at the wrong delay. Nothing was removed, the log said
`locked`, and because the wide scan only ran unlocked, the guard was off too.

A reference window is now counted as having at least a hundredth of the loudest
window's energy (`delay.rs`, `WINDOW_FLOOR`). Windows that all contain speech are
unaffected; near-silence can no longer outbid them. The regression test is
`an_answer_given_with_confidence_is_the_right_one`: being unsure is allowed, being sure
and wrong is not. Every earlier test probed with stationary noise, which has no quiet
windows to be fooled by — **test the canceller with speech that has silences in it.**

## The floor under the canceller

An unlocked canceller subtracts nothing: the capture passes straight through. That was
the design and it had nothing under it — for the first second of every share, after
every re-seat, for as long as a wide scan takes, and for good on any machine where the
lock never comes, the far end's voice went back to them at full level. Every failure of
the canceller was the fault it exists to prevent.

`aec/duck.rs` stands behind it. While there is **no lock** and the far end has been
audible recently enough for its echo to be in the capture (the search range once the
reader is seated; three and a half seconds before that), the share's audio is sent
**20 dB down**, ramped within a frame on the way down and over a fifth of a second on
the way back. Normally that is the first second of a share and nobody notices. Where
the lock never arrives, the share's sound drops whenever the other person speaks — a
degraded share, logged as such:

```text
[media] share-audio echo: no lock while the far end was audible — the share's sound was
sent 20 dB down for 840 ms rather than send their voice back to them
```

One case is exempt, because there the lock *rightly* never comes: on Windows the share
captures the default output (WASAPI loopback), whichever device the call was told to
play into. If those are two devices, the far end's voice is not in the capture at all —
there is no echo to guard against, and a floor that waits for the canceller would turn
the share down every time they speak, for the whole share. So when the call's playout
device is not the one being captured, nothing is turned down, and the log says why
(`the call is playing into a different device from the one the share captures`). On
Linux the capture is the monitor of the very sink the playout is attached to, so the
two are the same device by construction.

What it does not cover: a lock that holds but removes only part of the echo, because
something between the mixer and the capture changed the samples (a 44.1 kHz endpoint,
an equaliser, virtual surround, loudness equalisation — measured at 3 to 26 dB of
removal instead of 80). That is a quieter echo, not a full-level one.

## The microphone's canceller

Until this was added the desktop microphone had **no echo cancellation at all**. The
audio module's docs said the platform stacks "carry the AEC when speakers are used";
nothing this code opens does. A cpal input stream is a plain capture on WASAPI, ALSA and
PipeWire alike. Anyone on loudspeakers, on open-backed headphones, or with a headset
loud enough for its own microphone to hear, sent the far end's voice straight back to
them — "I hear myself when I talk" — and from the offending end it is inaudible.

`audio/echo.rs` runs WebRTC's AEC3 (through `sonora`, a pure-Rust port) in the capture
callback, ahead of RNNoise, on the same 10 ms blocks. Measured through the module
against a simulated room: 25+ dB removed across 40–350 ms of delay within a few seconds,
with someone talking over the echo coming through within 3 dB of where they went in.
Cost is about 0.07 ms per 10 ms block.

Things worth knowing before touching it:

- **It reads the same reference** the share canceller does, but not in lockstep. The
  mixer publishes 20 ms at a time when the sound card asks; the microphone delivers on
  its own period; they cannot be made to agree. So before each 10 ms of microphone,
  everything published since the last one is handed over as render — which is how
  WebRTC's own capture thread starts every call. No alignment is computed here.
- **The delay is AEC3's to find, out to about 0.9 s.** As shipped it looks about 480 ms
  back (five matched filters) and past that it does not degrade, it stops: 62 dB removed
  at 470 ms, 1 dB at 500. `far_reaching()` gives it ten — working at 900 ms, not at
  1000 — for 15 µs more per block. Most desktop paths are 60–150 ms; the ones that are
  not are televisions, soundbars and Bluetooth speakers.
- **A stalled capture skips, it does not replay.** More than 250 ms of unread reference
  is dropped down to the newest 250 ms.
- **It can be switched off** (call settings → Echo cancellation, persisted, default on)
  for a headset that sounds wrong with it. Off is a true bypass.
- **It reports.** Every 5 s under `--debug`:
  `mic echo cancellation: on — echo path 85 ms after playout, removing 31.2 dB`. AEC3
  always reports *a* delay — 0 when it has found none — so "0 ms, removing nothing" is
  reported as what it is: `no echo path found: either none reaches the microphone (a
  headset), or it arrives more than ~0.9 s after playout`.
- **Lost capture costs about a second of echo each time.** A burst delivered late is
  harmless; 20 ms of capture that never arrives leaves the canceller a block out of
  step until it re-converges. Nothing here makes those rare yet (the callbacks run at
  normal priority) — if "echo comes and goes under load" is ever reported, look there.
- **Only what the mixer plays is cancelled.** Ringback, the notification ping, a voice
  message played from the chat during a call, another application: none are in the
  reference, and none are removed from the microphone.
- **The ring is wiped when the call's playout stream ends** (`aec::Claim`): it holds
  the last five seconds of what the far end said, decrypted, and is process-wide.
- **Debug builds optimise it** (`[profile.dev.package.sonora*]`): unoptimised it costs
  more than the block it is processing.
- **Known gap: two call sessions at once.** The reference ring has one publisher, the
  newest playout stream ("One publisher" below). A group call is one session and is
  covered whole. A 1:1 call running alongside a group call, or a reconnect overlapping
  the session it replaces, plays the older session through a stream that is not
  publishing — so for as long as both are live, the older one's far end is not in the
  reference and is not cancelled.

Android is untouched: its capture is a `VOICE_COMMUNICATION` recorder with the
platform's hardware canceller behind it.

## Measuring it yourself

See [clients/README.md](../clients/README.md#measuring-the-call-audio-path-locally). The
whole path is testable on any Linux desktop with a sound server, using production code end
to end — real playout, real monitor capture, real suppressor. Nothing is simulated. There
is no reason to ever debug this by shipping a build to another person again.

**Those tests play audible noise through the speakers.** Headphones off first.
