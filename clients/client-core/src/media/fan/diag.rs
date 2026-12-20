//! The share's account of itself, for the log: everything a first look at a real share
//! needs to see — per pair its verified rate, rung, `quiet`, holds and trials; per share the
//! counted viewers, the binding one, starvation — and what each viewer asked and is sent.

use std::fmt;
use std::time::{Duration, Instant};

use super::*;

/// One viewer, as [`Fan::diag`] saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewerDiag {
    pub id: u32,
    pub wanted: Layer,
    pub layer: Layer,
    pub reduced: bool,
    pub counted: bool,
    pub opening: bool,
    pub keyless: bool,
    /// Waiting, after a failed opening, to open again once the uplink is calm.
    pub reopen: bool,
    pub steered: bool,
    /// What its `Path` has been shown to carry, kbit/s; its rung; its pace, kbit/s.
    pub verified_kbps: u32,
    pub rung: usize,
    pub pace_kbps: u32,
    /// How late the voice is on its pair, and how late its `Path` has learned the pair runs
    /// by itself (`Path::quiet`).
    pub late: Option<Duration>,
    pub quiet: Duration,
    pub holding: bool,
    pub trying: bool,
    /// How long ago it last held, last tried a rung, and last was late alone (the evidence
    /// rule's); `None`: never.
    pub held_ago: Option<Duration>,
    pub tried_ago: Option<Duration>,
    pub lone_ago: Option<Duration>,
    /// When it is next tried on the full stream, if moved off it.
    pub retry_in: Option<Duration>,
    pub demoted: u32,
    pub abandoned: u32,
    /// Of those thrown away, how many its own pace explained ([`Rules::own_pace`]).
    pub paced_out: u32,
}

/// The share, as [`Fan::diag`] saw it.
#[derive(Debug, Clone, PartialEq)]
pub struct FanDiag {
    pub rung: usize,
    pub bitrate: u32,
    pub fps: f32,
    pub width: u32,
    /// The rung the Fan's own estimate of the uplink gives each copy (see `fair`).
    pub fair: Option<usize>,
    pub counted: Vec<u32>,
    pub binding: Option<u32>,
    pub starved: bool,
    pub thumb_every: Duration,
    /// What the copies were last measured to get each of the uplink while it queued under
    /// them all, kbit/s, and what that says (`collapse`): short of the bottom rung, the
    /// bottom rung being tried, or shown short.
    pub uplink_kbps: Option<u32>,
    pub uplink: &'static str,
    pub viewers: Vec<ViewerDiag>,
}

impl Fan {
    /// What the share is doing, for the engine's log ([`FanDiag`]'s `Display` is one line).
    pub fn diag(&self, now: Instant) -> FanDiag {
        let counted = self.counted_ids();
        let ago = |at: Option<Instant>| at.map(|at| now.saturating_duration_since(at));
        let rung = self.rung();
        let (measured, uplink) = self.uplink_said(now);
        FanDiag {
            rung: self.rung,
            bitrate: rung.bitrate,
            fps: rung.fps,
            width: self.width,
            fair: self.fair_rung(),
            binding: self.binding(),
            starved: self.starved(),
            thumb_every: self.thin.every,
            uplink_kbps: measured.map(|m| (m / 1000.0) as u32),
            uplink,
            viewers: self
                .viewers
                .iter()
                .map(|v| ViewerDiag {
                    id: v.id,
                    wanted: v.wanted,
                    layer: v.layer,
                    reduced: v.reduced(),
                    counted: counted.contains(&v.id),
                    opening: v.opening.is_some(),
                    keyless: v.keyless,
                    reopen: v.reopen,
                    steered: v.path.steered(),
                    verified_kbps: (v.path.verified() / 1000.0) as u32,
                    rung: v.path.rung_index(SCREEN),
                    pace_kbps: v.path.pace(now) / 1000,
                    late: v.path.late(now),
                    quiet: v.path.quiet(),
                    holding: v.path.holding(),
                    trying: v.path.trying(),
                    held_ago: ago(v.held_at),
                    tried_ago: ago(v.tried_at),
                    lone_ago: ago(v.lone_at),
                    retry_in: v.retry_at().map(|at| at.saturating_duration_since(now)),
                    demoted: v.demoted,
                    abandoned: v.abandoned,
                    paced_out: v.paced_out,
                })
                .collect(),
            counted,
        }
    }

    /// How the share is being steered, in a sentence (the encoder's account line).
    pub fn describe(&self, now: Instant) -> String {
        self.diag(now).to_string()
    }
}

fn layer(l: Layer) -> &'static str {
    match l {
        Layer::Full => "H",
        Layer::Thumb => "T",
        Layer::None => "-",
    }
}

impl fmt::Display for ViewerDiag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = |d: Option<Duration>| d.map_or("-".into(), |d| d.as_millis().to_string());
        let asks = if self.wanted != self.layer {
            format!("(asks {})", layer(self.wanted))
        } else {
            String::new()
        };
        write!(
            f,
            "{}:{}{asks}{}{}{}{} r{} v{}k p{}k late {} q{}",
            self.id,
            layer(self.layer),
            if self.counted { "c" } else { "" },
            if self.opening { "o" } else { "" },
            if self.keyless { "k" } else { "" },
            if self.reopen { "R" } else { "" },
            self.rung,
            self.verified_kbps,
            self.pace_kbps,
            ms(self.late),
            self.quiet.as_millis(),
        )?;
        if self.holding {
            write!(f, " HOLD")?;
        }
        if self.trying {
            write!(f, " TRY")?;
        }
        write!(
            f,
            " held {} tried {} lone {}",
            ms(self.held_ago),
            ms(self.tried_ago),
            ms(self.lone_ago)
        )?;
        if let Some(d) = self.retry_in {
            write!(f, " retry in {}s", d.as_secs())?;
        }
        if self.demoted + self.abandoned > 0 {
            write!(f, " moved {} dropped {}", self.demoted, self.abandoned)?;
        }
        if self.paced_out > 0 {
            write!(f, " ({} its pace's)", self.paced_out)?;
        }
        if !self.steered {
            write!(f, " unsteered")?;
        }
        Ok(())
    }
}

impl fmt::Display for FanDiag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "fan r{} ({}k@{} w{}) fair {} counted {:?} binding {} thumbs every {}ms{}{}",
            self.rung,
            self.bitrate / 1000,
            self.fps,
            self.width,
            self.fair.map_or("-".into(), |r| format!("r{r}")),
            self.counted,
            self.binding.map_or("-".into(), |b| b.to_string()),
            self.thumb_every.as_millis(),
            self.uplink_kbps.map_or(String::new(), |k| format!(
                " uplink {k}k/copy{}{}",
                if self.uplink.is_empty() { "" } else { " " },
                self.uplink
            )),
            if self.starved { " STARVED" } else { "" },
        )?;
        for v in &self.viewers {
            write!(f, " | {v}")?;
        }
        Ok(())
    }
}
