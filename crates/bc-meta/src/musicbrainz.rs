//! MusicBrainz: album, artist and track names from the disc's table of contents.

use serde_json::Value;
use sha1::{Digest, Sha1};

use crate::{DiscToc, MetaError, http_get};

/// The MusicBrainz disc ID: a SHA-1 of the TOC, Base64 with `._-` in place of `+/=`.
pub fn disc_id(toc: &DiscToc) -> String {
    let toc = toc.audio_session();
    let first = toc.tracks.first().map(|t| t.number).unwrap_or(1);
    let last = toc.tracks.last().map(|t| t.number).unwrap_or(1);
    let mut s = format!("{first:02X}{last:02X}{:08X}", toc.leadout + 150);
    for i in 1..=99u8 {
        let lba = toc.tracks.iter().find(|t| t.number == i).map(|t| t.lba + 150).unwrap_or(0);
        s.push_str(&format!("{lba:08X}"));
    }
    let digest = Sha1::digest(s.as_bytes());
    base64(&digest).replace('+', ".").replace('/', "_").replace('=', "-")
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in data.chunks(3) {
        let b = [c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 0x3F) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Album {
    pub title: String,
    pub artist: String,
    pub date: Option<String>,
    /// Track titles and artists, in disc order.
    pub tracks: Vec<(String, String)>,
}

fn credit(v: &Value) -> String {
    v.get("artist-credit")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|c| {
                    let name = c.get("name").and_then(Value::as_str).unwrap_or("");
                    let join = c.get("joinphrase").and_then(Value::as_str).unwrap_or("");
                    format!("{name}{join}")
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Reads every release that contains the disc from a `/ws/2/discid` JSON response.
pub fn parse(json: &[u8], disc_id: &str) -> Result<Vec<Album>, MetaError> {
    let v: Value = serde_json::from_slice(json).map_err(|e| MetaError::Parse(e.to_string()))?;
    let releases = v.get("releases").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut out = Vec::new();
    for r in &releases {
        let media = r.get("media").and_then(Value::as_array).cloned().unwrap_or_default();
        let medium = media
            .iter()
            .find(|m| {
                m.get("discs")
                    .and_then(Value::as_array)
                    .is_some_and(|d| d.iter().any(|d| d.get("id").and_then(Value::as_str) == Some(disc_id)))
            })
            .or(media.first());
        let Some(medium) = medium else { continue };
        let album_artist = credit(r);
        let tracks = medium
            .get("tracks")
            .and_then(Value::as_array)
            .map(|ts| {
                ts.iter()
                    .map(|t| {
                        let title = t.get("title").and_then(Value::as_str).unwrap_or("").to_string();
                        let artist = credit(t);
                        (title, if artist.is_empty() { album_artist.clone() } else { artist })
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.push(Album {
            title: r.get("title").and_then(Value::as_str).unwrap_or("").to_string(),
            artist: album_artist,
            date: r.get("date").and_then(Value::as_str).map(String::from).filter(|d| !d.is_empty()),
            tracks,
        });
    }
    Ok(out)
}

/// Looks the disc up on musicbrainz.org. Returns the matching releases, best first.
pub fn lookup(toc: &DiscToc) -> Result<Vec<Album>, MetaError> {
    let id = disc_id(toc);
    let url = format!("https://musicbrainz.org/ws/2/discid/{id}?inc=recordings+artist-credits&fmt=json");
    match http_get(&url)? {
        Some(json) => parse(&json, &id),
        None => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TocTrack;

    #[test]
    fn disc_id_matches_the_musicbrainz_documentation() {
        // https://musicbrainz.org/doc/Disc_ID_Calculation: TOC "1 6 95462 150 15363 32314 46592 63414 80489".
        let starts = [150u32, 15_363, 32_314, 46_592, 63_414, 80_489];
        let toc = DiscToc {
            tracks: starts.iter().enumerate().map(|(i, &s)| TocTrack { number: i as u8 + 1, lba: s - 150, audio: true }).collect(),
            leadout: 95_462 - 150,
        };
        assert_eq!(disc_id(&toc), "49HHV7Eb8UKF3aQiNmu1GR8vKTY-");
    }

    #[test]
    fn parses_a_release() {
        let json = br#"{"releases":[{"title":"Album","date":"1999","artist-credit":[{"name":"A","joinphrase":" & "},{"name":"B"}],
            "media":[{"discs":[{"id":"other"}],"tracks":[]},{"discs":[{"id":"xyz"}],"tracks":[
              {"title":"One","artist-credit":[]},{"title":"Two","artist-credit":[{"name":"Guest"}]}]}]}]}"#;
        let a = parse(json, "xyz").unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].artist, "A & B");
        assert_eq!(a[0].date.as_deref(), Some("1999"));
        assert_eq!(a[0].tracks, vec![("One".into(), "A & B".into()), ("Two".into(), "Guest".into())]);
    }
}
