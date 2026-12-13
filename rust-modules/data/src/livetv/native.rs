//! **Playing a Tunarr channel's programme from Plex itself** — direct play instead of Tunarr's
//! transcoded MPEG-TS.
//!
//! Tunarr answers `GET /api/channels/{uuid}/native-playback` with what a channel airs at this
//! moment: the programme, how far into it the channel is (`seekOffsetMs`) and how long it has left
//! on the schedule (`remainingMs`). A Tunarr build that also names the programme's ORIGIN (the
//! `source` object: the media server's machine identifier and the item's ratingKey on it) lets a
//! client that can reach that server play the original file from that offset, which is what this
//! module resolves:
//!
//! * [`channel_id_of`] — the channel's UUID and Tunarr's origin, out of the lineup URL
//!   (`{origin}/stream/channels/{uuid}.ts`, always that shape in `hdhrApi.ts`).
//! * [`parse`] — the response, read softly. Pure.
//! * [`resolve`] — the blocking half the tuner runs on a worker: the fetch, the Plex server the
//!   source names among the ones the viewer's account reaches (by machine identifier — a
//!   ratingKey means nothing on any other server), and that item's metadata for its Part and
//!   codecs.
//!
//! Anything short of a playable Plex item answers [`Outcome::Stream`] and the tune plays Tunarr's
//! stream as before: a Tunarr without the route or without `source` (upstream Tunarr), a local
//! file, filler (`flex`), a server this profile cannot reach, an item it cannot read. Filler names
//! when it ends, so the tuner can come back to the programme after it.
//!
//! The route is read-only on Tunarr's side and nothing here writes to Plex: playback of the item
//! is resolved quietly (`route::request_play_channel`), as a virtual channel's is.

use crate::vchannel::schedule::Program;
use plx_plex::http::{self, Method};
use plx_plex::plex::{Origin, ServerId};
use serde_json::Value;

/// The programme a channel airs, as the route describes it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Airing {
    /// How far into the programme the channel is, at the moment Tunarr answered.
    pub seek_offset_ms: i64,
    /// How long the programme has left on the channel's schedule from that moment. Shorter than
    /// the file's remainder when the schedule cuts the programme.
    pub remaining_ms: i64,
    /// Where the file lives, when Tunarr says (`None` for a local file or an older Tunarr).
    pub source: Option<Source>,
}

/// The `source` object: which media server, and the item's key on it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Source {
    /// `plex`, `jellyfin` or `emby`; only `plex` is playable here.
    pub kind: String,
    /// The server's machine identifier, when Tunarr has stored it.
    pub server: String,
    /// The item's ratingKey on that server.
    pub key: String,
}

/// What the route says is on now and whether what follows names a Plex item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    pub current: Now,
    /// The programme after this one is a Plex item Tunarr names — so when the stream has to play
    /// now (filler, a local file, a programme about to end), a tune when this one ends may play
    /// directly. Never true on a Tunarr that names no sources, which therefore never re-tunes.
    pub next_direct: bool,
}

/// One item of the route: a programme, filler, or Tunarr's error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Now {
    Content(Airing),
    /// Filler for `remaining_ms` more.
    Flex { remaining_ms: i64 },
    /// Tunarr could not say (its `error` item), or the answer was unreadable.
    Unknown,
}

/// What a tune should play.
#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// The programme's own file, from `offset_ms`, until the item reaches `end_ms` (where the
    /// channel's schedule moves on). [`resolve`]'s `offset_ms` includes the time the resolve itself
    /// took, since the channel kept airing meanwhile.
    Direct { program: Program, offset_ms: i64, end_ms: i64 },
    /// Tunarr's stream. `until_ms`, when set, is how long until what Tunarr airs can be played
    /// directly (the next programme names a Plex item), when a fresh tune should try again.
    Stream { until_ms: Option<i64> },
}

/// `(origin, channel uuid)` out of a lineup URL: `http://192.0.2.20:8000/stream/channels/<uuid>.ts`
/// → `("http://192.0.2.20:8000", "<uuid>")`. `None` for a URL of any other shape (another
/// HDHomeRun-compatible server, a virtual channel).
pub fn channel_id_of(url: &str) -> Option<(String, String)> {
    let origin = super::hdhr::origin_of(url)?;
    let path = url[origin.len()..].split(['?', '#']).next().unwrap_or("");
    let file = path.strip_prefix("/stream/channels/")?;
    let id = file.strip_suffix(".ts")?;
    let plausible = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    plausible.then(|| (origin, id.to_owned()))
}

fn int(v: &Value, key: &str) -> Option<i64> {
    let n = v.get(key)?;
    n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).map(str::trim).unwrap_or_default().to_owned()
}

/// Parse a `native-playback` response. `None` when the body is not the route's JSON at all (a
/// Tunarr too old to have it answers its web page or a 404).
pub fn parse(body: &[u8]) -> Option<Answer> {
    let v: Value = serde_json::from_slice(body).ok()?;
    let current = item(v.get("current")?);
    let next_direct = v.get("next").map(item).is_some_and(|n| matches!(&n, Now::Content(a) if plex_source(a).is_some()));
    Some(Answer { current, next_direct })
}

fn item(current: &Value) -> Now {
    match current.get("type").and_then(Value::as_str) {
        Some("content") => {
            let source = current.get("source").filter(|s| s.is_object()).map(|s| Source {
                kind: text(s, "type"),
                server: text(s, "serverIdentifier"),
                key: text(s, "externalKey"),
            });
            Now::Content(Airing {
                seek_offset_ms: int(current, "seekOffsetMs").unwrap_or(0).max(0),
                remaining_ms: int(current, "remainingMs").unwrap_or(0).max(0),
                source,
            })
        }
        Some("flex") => Now::Flex { remaining_ms: int(current, "remainingMs").unwrap_or(0).max(0) },
        _ => Now::Unknown,
    }
}

/// The Plex item `airing` can be played as: its source must be a Plex server, named, with a key.
pub fn plex_source(airing: &Airing) -> Option<&Source> {
    airing.source.as_ref().filter(|s| s.kind == "plex" && !s.server.is_empty() && !s.key.is_empty())
}

/// The shortest programme worth playing directly: closer to its end than this, the resolve and the
/// start would outlast what is left, so the stream plays and the next tune catches the next one.
pub const MIN_DIRECT_MS: i64 = 15_000;

/// What `answer` should be played as, given how a Plex item is found. Pure over `find`, which
/// maps a `(machine id, ratingKey)` to the programme (and its server) when this profile can read it.
pub fn decide(answer: &Answer, find: impl FnOnce(&Source) -> Option<Program>) -> Outcome {
    let stream = |remaining_ms: i64| Outcome::Stream { until_ms: answer.next_direct.then_some(remaining_ms) };
    match &answer.current {
        Now::Content(a) => {
            if a.remaining_ms < MIN_DIRECT_MS {
                return stream(a.remaining_ms);
            }
            match plex_source(a).and_then(find) {
                Some(program) => Outcome::Direct { program, offset_ms: a.seek_offset_ms, end_ms: a.seek_offset_ms + a.remaining_ms },
                None => stream(a.remaining_ms),
            }
        }
        Now::Flex { remaining_ms } => stream(*remaining_ms),
        Now::Unknown => Outcome::Stream { until_ms: None },
    }
}

/// The item a source names, on the server this profile reaches it through.
fn find_plex(s: &Source) -> Option<Program> {
    let sid: ServerId = plx_plex::plex::id_of_machine(&s.server)?;
    let item = plx_plex::plex::client_for(sid)?.metadata(&s.key)?;
    if item.media.is_empty() {
        return None;
    }
    Some(crate::vchannel::catalog::programme_of(&item, sid.raw(), None))
}

/// **Blocking**: ask Tunarr what the channel at `url` airs now and resolve it to a Plex item when
/// it can be played directly. Run on a worker. Every failure is [`Outcome::Stream`].
pub fn resolve(url: &str) -> Outcome {
    let Some((origin, id)) = channel_id_of(url) else { return Outcome::Stream { until_ms: None } };
    let Some(o) = Origin::parse(&origin) else { return Outcome::Stream { until_ms: None } };
    let path = format!("/api/channels/{id}/native-playback");
    // Tunarr's offset is for the moment it answered; the item read below takes time too.
    let asked = std::time::Instant::now();
    let answer = match http::request_bulk(&o, &path, Method::Get, &["Accept: application/json"], None) {
        Some(reply) if (200..300).contains(&reply.status) => parse(&reply.body),
        Some(reply) => {
            plx_base::eventlog::log(&format!("livetv: native-playback HTTP {}", reply.status));
            None
        }
        None => None,
    };
    let Some(answer) = answer else { return Outcome::Stream { until_ms: None } };
    let mut outcome = decide(&answer, find_plex);
    if let Outcome::Direct { offset_ms, .. } = &mut outcome {
        *offset_ms += i64::try_from(asked.elapsed().as_millis()).unwrap_or(0);
    }
    match (&answer.current, &outcome) {
        (Now::Content(a), Outcome::Stream { .. }) => plx_base::eventlog::log(&format!(
            "livetv: direct play unavailable (source={:?})",
            a.source.as_ref().map(|s| (s.kind.as_str(), !s.server.is_empty(), !s.key.is_empty()))
        )),
        (Now::Flex { .. }, _) => plx_base::eventlog::log("livetv: the channel airs filler; playing Tunarr's stream"),
        _ => {}
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "0b3c8a52-6f0e-4c71-9d2e-7a1f2b3c4d5e";

    #[test]
    fn a_lineup_url_names_the_channel() {
        let url = format!("http://192.0.2.20:8000/stream/channels/{UUID}.ts");
        assert_eq!(channel_id_of(&url), Some(("http://192.0.2.20:8000".into(), UUID.into())));
        assert_eq!(channel_id_of(&format!("{url}?token=x")).map(|c| c.1), Some(UUID.into()));
        assert_eq!(channel_id_of("plxvc:123"), None);
        assert_eq!(channel_id_of("http://192.0.2.20:5004/auto/v5.1"), None, "a broadcast HDHomeRun has no Tunarr id");
        assert_eq!(channel_id_of("http://192.0.2.20:8000/stream/channels/../x.ts"), None);
        assert_eq!(channel_id_of("http://192.0.2.20:8000/stream/channels/.ts"), None);
    }

    const PLEX_EPISODE: &str = r#"{"type":"content","itemStartedAtMs":1699999400000,"remainingMs":1200000,"seekOffsetMs":600000,
        "programId":"a","title":"Show","streamUrl":"x","durationMs":1800000,
        "source":{"type":"plex","mediaSourceId":"m","mediaSourceName":"Home","serverIdentifier":"abc123","externalKey":"4567"}}"#;
    const UNNAMED: &str = r#"{"type":"content","itemStartedAtMs":0,"remainingMs":1200000,"seekOffsetMs":0,"programId":"a","title":"T","streamUrl":"x"}"#;
    const FLEX: &str = r#"{"type":"flex","itemStartedAtMs":0,"remainingMs":90000}"#;

    fn body(current: &str, next: Option<&str>) -> Vec<u8> {
        let next = next.map(|n| format!(r#","next":{n}"#)).unwrap_or_default();
        format!(r#"{{"channelId":"{UUID}","channelNumber":3,"channelName":"Sitcoms","serverTimeMs":1700000000000,"current":{current}{next}}}"#).into_bytes()
    }

    #[test]
    fn a_programme_with_its_source_parses() {
        let answer = parse(&body(PLEX_EPISODE, Some(FLEX))).unwrap();
        let Now::Content(a) = &answer.current else { panic!("{answer:?}") };
        assert_eq!(a.seek_offset_ms, 600_000);
        assert_eq!(a.remaining_ms, 1_200_000);
        assert_eq!(plex_source(a), Some(&Source { kind: "plex".into(), server: "abc123".into(), key: "4567".into() }));
        assert!(!answer.next_direct, "filler follows");
        assert!(parse(&body(FLEX, Some(PLEX_EPISODE))).unwrap().next_direct);
        assert!(!parse(&body(FLEX, None)).unwrap().next_direct);
    }

    #[test]
    fn upstream_tunarr_filler_and_errors_play_the_stream() {
        // Upstream Tunarr names no source anywhere: the stream plays, and nothing asks to re-tune.
        let upstream = parse(&body(UNNAMED, Some(UNNAMED))).unwrap();
        assert_eq!(decide(&upstream, |_| panic!("nothing to look up")), Outcome::Stream { until_ms: None });
        let flex = parse(&body(FLEX, Some(UNNAMED))).unwrap();
        assert_eq!(flex.current, Now::Flex { remaining_ms: 90_000 });
        assert_eq!(decide(&flex, |_| None), Outcome::Stream { until_ms: None });
        // Filler before a programme Plex can play: the stream now, a tune again when it ends.
        let flex = parse(&body(FLEX, Some(PLEX_EPISODE))).unwrap();
        assert_eq!(decide(&flex, |_| None), Outcome::Stream { until_ms: Some(90_000) });
        let error = parse(&body(r#"{"type":"error","message":"no","retryAfterMs":5000}"#, Some(PLEX_EPISODE))).unwrap();
        assert_eq!(decide(&error, |_| None), Outcome::Stream { until_ms: None });
        assert_eq!(parse(b"<html>"), None);
        assert_eq!(parse(b"{}"), None);
    }

    #[test]
    fn only_a_named_plex_item_this_profile_reads_plays_directly() {
        let airing = |kind: &str, server: &str, remaining: i64| Answer {
            current: Now::Content(Airing {
                seek_offset_ms: 60_000,
                remaining_ms: remaining,
                source: Some(Source { kind: kind.into(), server: server.into(), key: "4567".into() }),
            }),
            next_direct: true,
        };
        let program = Program { rk: "4567".into(), sid: 1, ..Default::default() };
        let found = |s: &Source| (s.server == "abc123").then(|| program.clone());
        assert_eq!(
            decide(&airing("plex", "abc123", 600_000), found),
            Outcome::Direct { program: program.clone(), offset_ms: 60_000, end_ms: 660_000 }
        );
        assert_eq!(
            decide(&airing("plex", "elsewhere", 600_000), found),
            Outcome::Stream { until_ms: Some(600_000) },
            "a server this profile cannot reach: the stream, and the next programme may be another server's"
        );
        assert_eq!(decide(&airing("plex", "", 600_000), |_| panic!("no server to ask")), Outcome::Stream { until_ms: Some(600_000) });
        assert_eq!(decide(&airing("jellyfin", "abc123", 600_000), |_| panic!("not Plex")), Outcome::Stream { until_ms: Some(600_000) });
        assert_eq!(
            decide(&airing("plex", "abc123", 5_000), |_| panic!("too close to its end to resolve")),
            Outcome::Stream { until_ms: Some(5_000) }
        );
    }
}
