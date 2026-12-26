//! What two Kernls say when one visits the other's city. A closed list
//! that the city also holds on its side: this process refuses what is not in
//! it before the city ever sees it.

use serde::{Deserialize, Serialize};

use crate::wire::Refused;

/// Longest text in each field, in characters. The city cuts to less.
const SHORT: usize = 100;
const LONG: usize = 460;

type Who = (u32, String, u32, u8, String, String);
type Spot = (u32, f64, f64, f64, u8, String);

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Nature {
    warm: f64,
    curious: f64,
    driven: f64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Other {
    id: u32,
    name: String,
    card: String,
    person: bool,
    tag: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Line {
    me: bool,
    who: String,
    says: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct News {
    at: String,
    text: String,
}

/// From the visitor.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
#[rustfmt::skip]
pub enum Up {
    Hello { v: u8, key: String, sig: String },
    Watch { on: bool },
    Join { name: String, look: u32 },
    Part {},
    Go { x: f64, z: f64, run: bool },
    Steer { x: f64, z: f64, run: bool },
    Hail { to: u32 },
    Bye { to: u32 },
    Tell { to: u32, text: String },
    Arrive { r#ref: u32, name: String, look: u32, nature: Nature, card: String, voice: bool },
    Depart { r#ref: u32, run: bool },
    Turn { n: u32, no: bool, says: String, mood: String, leaves: bool, goes: String },
    Plan { r#ref: u32, goes: String },
    Block { tags: Vec<String> },
    Report { id: u32 },
}

/// From the city.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
#[rustfmt::skip]
pub enum Down {
    Nonce { n: String },
    Ready { tag: String },
    Full {},
    Gone {},
    All { who: Vec<Who> },
    In { who: Who },
    Out { id: u32 },
    Do { p: Vec<(u32, String)> },
    At { p: Vec<Spot> },
    You { id: u32 },
    Mine { r#ref: u32, id: u32 },
    Left { r#ref: u32, seen: Vec<String> },
    Say { id: u32, text: String, mood: String },
    Hush { p: Vec<u32> },
    Answer { id: u32, text: String, leaves: bool, no: String },
    Call { id: u32, now: String },
    Word { id: u32, text: String },
    Turn { n: u32, r#ref: u32, place: String, others: Vec<Other>, lines: Vec<Line>, last: bool },
    Sky { day: u32, hour: f64, weather: String, event: String },
    News { p: Vec<News> },
}

fn text(max: usize, all: &[&str]) -> Result<(), Refused> {
    all.iter()
        .all(|s| s.chars().count() <= max && !s.chars().any(crate::wire::hides))
        .then_some(())
        .ok_or(Refused::BadText)
}

fn few(n: usize, max: usize) -> Result<(), Refused> {
    (n <= max).then_some(()).ok_or(Refused::TooBig)
}

fn place(v: &[f64]) -> Result<(), Refused> {
    v.iter()
        .all(|v| v.is_finite() && v.abs() <= 1000.0)
        .then_some(())
        .ok_or(Refused::BadPlace)
}

impl Up {
    pub fn check(&self) -> Result<(), Refused> {
        match self {
            Up::Hello { key, sig, .. } => text(SHORT, &[key, sig]),
            Up::Join { name, .. } => text(SHORT, &[name]),
            Up::Go { x, z, .. } | Up::Steer { x, z, .. } => place(&[*x, *z]),
            Up::Tell { text: t, .. } => text(LONG, &[t]),
            Up::Arrive {
                name, card, nature, ..
            } => {
                place(&[nature.warm, nature.curious, nature.driven])?;
                text(SHORT, &[name, card])
            }
            Up::Turn {
                says, mood, goes, ..
            } => {
                text(LONG, &[says])?;
                text(SHORT, &[mood, goes])
            }
            Up::Plan { goes, .. } => text(SHORT, &[goes]),
            Up::Block { tags } => {
                few(tags.len(), 100)?;
                tags.iter().try_for_each(|t| text(SHORT, &[t]))
            }
            _ => Ok(()),
        }
    }
}

impl Down {
    pub fn check(&self) -> Result<(), Refused> {
        let who = |w: &Who| text(SHORT, &[&w.1, &w.4, &w.5]);
        match self {
            Down::Nonce { n } => text(SHORT, &[n]),
            Down::Ready { tag } => text(SHORT, &[tag]),
            Down::All { who: all } => {
                few(all.len(), 300)?;
                all.iter().try_for_each(who)
            }
            Down::In { who: w } => who(w),
            Down::Do { p } => {
                few(p.len(), 300)?;
                p.iter().try_for_each(|(_, s)| text(SHORT, &[s]))
            }
            Down::At { p } => {
                few(p.len(), 300)?;
                p.iter().try_for_each(|s| {
                    place(&[s.1, s.2, s.3])?;
                    text(SHORT, &[&s.5])
                })
            }
            Down::Left { seen, .. } => {
                few(seen.len(), 40)?;
                seen.iter().try_for_each(|s| text(SHORT, &[s]))
            }
            Down::Say { text: t, mood, .. } => text(LONG, &[t, mood]),
            Down::Call { now, .. } => text(SHORT, &[now]),
            Down::Word { text: t, .. } => text(LONG, &[t]),
            Down::Hush { p } => few(p.len(), 300),
            Down::Answer { text: t, no, .. } => text(LONG, &[t, no]),
            Down::Turn {
                place: at,
                others,
                lines,
                ..
            } => {
                few(others.len(), 3)?;
                few(lines.len(), 12)?;
                text(SHORT, &[at])?;
                others
                    .iter()
                    .try_for_each(|o| text(SHORT, &[&o.name, &o.card, &o.tag]))?;
                lines.iter().try_for_each(|l| {
                    text(SHORT, &[&l.who])?;
                    text(LONG, &[&l.says])
                })
            }
            Down::Sky {
                hour,
                weather,
                event,
                ..
            } => {
                place(&[*hour])?;
                text(SHORT, &[weather, event])
            }
            Down::News { p } => {
                few(p.len(), 30)?;
                p.iter().try_for_each(|n| text(LONG, &[&n.at, &n.text]))
            }
            _ => Ok(()),
        }
    }
}
