//! Everything two instances can say to each other. The list is closed: there
//! is no message that asks for a file, a record, a tool or a command.

use serde::{Deserialize, Serialize};

use crate::city::{Down, Up};

/// Largest frame accepted. Checked before anything is allocated.
pub const MAX_FRAME: usize = 2048;
pub const MAX_NAME: usize = 40;
pub const MAX_TEXT: usize = 400;
/// Half the side of the map, in metres.
pub const MAX_COORD: f32 = 2000.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case", deny_unknown_fields)]
pub enum Msg {
    Hello {
        name: String,
    },
    Say {
        text: String,
    },
    Move {
        x: f32,
        y: f32,
    },
    /// "I would like to meet you", with a reason.
    Meet {
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    TooBig,
    NotInTheList,
    BadText,
    BadPlace,
    TooFast,
}

impl Refused {
    pub fn why(self) -> &'static str {
        match self {
            Refused::TooBig => "too_big",
            Refused::NotInTheList => "not_in_the_list",
            Refused::BadText => "bad_text",
            Refused::BadPlace => "bad_place",
            Refused::TooFast => "too_fast",
        }
    }
}

/// Control characters and direction overrides can hide or reorder what the
/// reader sees.
pub(crate) fn hides(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
}

fn clean(s: &str, max: usize) -> bool {
    !s.trim().is_empty() && s.chars().count() <= max && !s.chars().any(hides)
}

/// What this end is, which settles what it may send and what it may hear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    /// Both sides use [`Msg`].
    #[default]
    Talk,
    /// Our city, somebody else visits.
    Host,
    /// Their city, we visit.
    Visitor,
}

fn pass<T: Serialize + serde::de::DeserializeOwned>(
    body: &[u8],
    check: impl Fn(&T) -> Result<(), Refused>,
) -> Result<serde_json::Value, Refused> {
    let msg: T = serde_json::from_slice(body).map_err(|_| Refused::NotInTheList)?;
    check(&msg)?;
    serde_json::to_value(&msg).map_err(|_| Refused::NotInTheList)
}

impl Role {
    fn read(self, body: &[u8]) -> Result<serde_json::Value, Refused> {
        match self {
            Role::Talk => pass::<Msg>(body, Msg::check),
            Role::Host => pass::<Up>(body, Up::check),
            Role::Visitor => pass::<Down>(body, Down::check),
        }
    }

    fn other(self) -> Role {
        match self {
            Role::Talk => Role::Talk,
            Role::Host => Role::Visitor,
            Role::Visitor => Role::Host,
        }
    }

    /// The most this end agrees to hear in one frame, and how often.
    pub fn hears(self) -> (usize, f32, f32) {
        match self {
            Role::Talk => (MAX_FRAME, Pace::BURST, Pace::PER_SECOND),
            Role::Host => (4096, 60.0, 30.0),
            Role::Visitor => (128 * 1024, 200.0, 100.0),
        }
    }

    pub fn decode(self, body: &[u8]) -> Result<serde_json::Value, Refused> {
        self.read(body)
    }

    /// Held to the same rules the other side will apply.
    pub fn encode(self, msg: &serde_json::Value) -> Result<Vec<u8>, Refused> {
        let raw = serde_json::to_vec(msg).map_err(|_| Refused::NotInTheList)?;
        let body =
            serde_json::to_vec(&self.other().read(&raw)?).map_err(|_| Refused::NotInTheList)?;
        if body.len() > self.other().hears().0 {
            return Err(Refused::TooBig);
        }
        let mut out = (body.len() as u32).to_be_bytes().to_vec();
        out.extend(body);
        Ok(out)
    }
}

impl Msg {
    /// The same rules on the way in and on the way out.
    pub fn check(&self) -> Result<(), Refused> {
        match self {
            Msg::Hello { name } => clean(name, MAX_NAME).then_some(()).ok_or(Refused::BadText),
            Msg::Say { text } | Msg::Meet { text } => {
                clean(text, MAX_TEXT).then_some(()).ok_or(Refused::BadText)
            }
            Msg::Move { x, y } => [x, y]
                .iter()
                .all(|v| v.is_finite() && v.abs() <= MAX_COORD)
                .then_some(())
                .ok_or(Refused::BadPlace),
        }
    }
}

/// A token bucket per connection.
pub struct Pace {
    left: f32,
    burst: f32,
    rate: f32,
    at: std::time::Instant,
}

impl Pace {
    pub const BURST: f32 = 40.0;
    pub const PER_SECOND: f32 = 20.0;

    pub fn new(now: std::time::Instant, burst: f32, rate: f32) -> Self {
        Self {
            left: burst,
            burst,
            rate,
            at: now,
        }
    }

    pub fn take(&mut self, now: std::time::Instant) -> Result<(), Refused> {
        let gained = now.duration_since(self.at).as_secs_f32() * self.rate;
        self.left = (self.left + gained).min(self.burst);
        self.at = now;
        if self.left < 1.0 {
            return Err(Refused::TooFast);
        }
        self.left -= 1.0;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn what_is_in_the_list_survives_the_trip() {
        for m in [
            Msg::Hello { name: "Ana".into() },
            Msg::Say {
                text: "¿Qué tal?".into(),
            },
            Msg::Move { x: 1.5, y: -3.0 },
            Msg::Meet {
                text: "busco a alguien que restaure muebles".into(),
            },
        ] {
            let v = serde_json::to_value(&m).unwrap();
            let e = Role::Talk.encode(&v).unwrap();
            assert_eq!(Role::Talk.decode(&e[4..]).unwrap(), v);
        }
    }

    #[test]
    fn anything_else_is_refused() {
        for raw in [
            r#"{"t":"read_file","path":"/etc/passwd"}"#,
            r#"{"t":"call_tool","name":"x"}"#,
            r#"{"t":"say","text":"hola","path":"/etc/passwd"}"#,
            r#"{"t":"say"}"#,
            r#"{"t":"say","text":{"a":1}}"#,
            r#"[]"#,
            "",
            "\u{0}",
        ] {
            assert_eq!(
                Role::Talk.decode(raw.as_bytes()),
                Err(Refused::NotInTheList),
                "{raw}"
            );
        }
    }

    #[test]
    fn hidden_or_long_text_is_refused() {
        for text in ["a\u{202E}b", "a\u{1b}[2Jb", "a\nb", "  ", "\u{200B}"] {
            assert_eq!(
                Msg::Say { text: text.into() }.check(),
                Err(Refused::BadText),
                "{text:?}"
            );
        }
        assert!(Msg::Say {
            text: "ñ".repeat(MAX_TEXT)
        }
        .check()
        .is_ok());
        assert!(Msg::Say {
            text: "ñ".repeat(MAX_TEXT + 1)
        }
        .check()
        .is_err());
        assert_eq!(Msg::Move { x: 1e9, y: 0.0 }.check(), Err(Refused::BadPlace));
        assert_eq!(
            Msg::Move {
                x: f32::NAN,
                y: 0.0
            }
            .check(),
            Err(Refused::BadPlace)
        );
    }

    #[test]
    fn a_flood_runs_out_and_recovers() {
        let t = Instant::now();
        let mut p = Pace::new(t, Pace::BURST, Pace::PER_SECOND);
        let ok = (0..100).filter(|_| p.take(t).is_ok()).count();
        assert_eq!(ok, Pace::BURST as usize);
        assert!(p.take(t + Duration::from_secs(1)).is_ok());
    }

    #[test]
    fn each_end_of_a_visit_only_hears_its_own_list() {
        let go = br#"{"t":"go","x":1.5,"z":2.0,"run":false}"#;
        let at = br#"{"t":"at","p":[[1,2.0,3.0,0.5,1,"wave"]]}"#;
        assert!(Role::Host.decode(go).is_ok());
        assert!(Role::Visitor.decode(at).is_ok());
        assert_eq!(Role::Visitor.decode(go), Err(Refused::NotInTheList));
        assert_eq!(Role::Host.decode(at), Err(Refused::NotInTheList));
        for raw in [
            r#"{"t":"read_file","path":"/etc/passwd"}"#,
            r#"{"t":"watch","on":true,"path":"/etc/passwd"}"#,
            r#"{"t":"say","text":"hola"}"#,
            // Meant for one's own agent: must never travel.
            r#"{"t":"tell","to":1,"text":"secreto","own":true}"#,
        ] {
            assert_eq!(
                Role::Host.decode(raw.as_bytes()),
                Err(Refused::NotInTheList),
                "{raw}"
            );
        }
        assert_eq!(
            Role::Host.decode(br#"{"t":"tell","to":1,"text":"a\u202eb"}"#),
            Err(Refused::BadText)
        );
        assert_eq!(
            Role::Host.decode(br#"{"t":"go","x":5000,"z":0,"run":true}"#),
            Err(Refused::BadPlace)
        );
        assert!(Role::Host.decode(br#"{"t":"part"}"#).is_ok());
    }
}
