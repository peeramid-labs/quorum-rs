//! The renditions a video with several audio or subtitle tracks is segmented
//! into, and the master playlist that names them by language.

use anyhow::Result;
use std::collections::HashMap;

mod language;

/// The `GROUP-ID` of the audio renditions.
pub const AUDIO_GROUP: &str = "audio";
/// The group every subtitle rendition belongs to in the master playlist.
pub const SUBTITLE_GROUP: &str = "subtitles";
/// The language tag of a track whose file names no language.
pub const UNDETERMINED_LANGUAGE: &str = "und";

/// The subtitle codecs ffmpeg converts to WebVTT; a picture-based subtitle
/// track has no text to convert and is left out.
const TEXT_SUBTITLE_CODECS: &[&str] = &["mov_text", "subrip", "webvtt", "ass", "ssa", "text"];

/// The file stem of the video rendition.
pub(super) const VIDEO_STEM: &str = "v";

/// One audio or subtitle track of an uploaded file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    /// The track's stream index in the file, which ffmpeg maps it by.
    pub index: u32,
    /// The track's shortest BCP-47 language tag, [`UNDETERMINED_LANGUAGE`] when the file names none.
    pub language: String,
    /// The `NAME` a player's track menu shows, unique among tracks of its kind.
    pub name: String,
}

/// The audio and subtitle tracks a video file carries.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tracks {
    /// The audio tracks, starting with the one a player plays unless told otherwise.
    pub audio: Vec<Track>,
    /// The text subtitle tracks in file order.
    pub subtitles: Vec<Track>,
    /// The file's duration in seconds, zero when the file states none.
    pub duration_seconds: f64,
    /// The first video stream's width and height in pixels, when the file states them.
    pub resolution: Option<(u32, u32)>,
}

#[derive(serde::Deserialize)]
struct Probe {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    format: Option<ProbeFormat>,
}

#[derive(serde::Deserialize)]
struct ProbeStream {
    index: u32,
    codec_type: Option<String>,
    codec_name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    disposition: Option<ProbeDisposition>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(serde::Deserialize)]
struct ProbeDisposition {
    #[serde(default)]
    default: u8,
}

#[derive(serde::Deserialize)]
struct ProbeFormat {
    duration: Option<String>,
}

impl Tracks {
    /// Reads the tracks out of ffprobe's JSON for the file.
    pub fn from_probe(json: &str) -> Result<Self> {
        let probe: Probe = serde_json::from_str(json)?;
        let mut tracks = Self {
            duration_seconds: probe
                .format
                .and_then(|format| format.duration)
                .and_then(|duration| duration.parse::<f64>().ok())
                .filter(|duration| duration.is_finite() && *duration > 0.0)
                .unwrap_or_default(),
            ..Self::default()
        };
        let mut default_audio = None;
        let mut audio_names = Vec::new();
        let mut subtitle_names = Vec::new();
        for stream in probe.streams {
            match stream.codec_type.as_deref() {
                Some("video") if tracks.resolution.is_none() => {
                    tracks.resolution = stream.width.zip(stream.height);
                }
                Some("audio") => {
                    if default_audio.is_none()
                        && stream.disposition.as_ref().is_some_and(|d| d.default == 1)
                    {
                        default_audio = Some(tracks.audio.len());
                    }
                    tracks.audio.push(track(&stream, &mut audio_names));
                }
                Some("subtitle")
                    if stream
                        .codec_name
                        .as_deref()
                        .is_some_and(|codec| TEXT_SUBTITLE_CODECS.contains(&codec)) =>
                {
                    tracks.subtitles.push(track(&stream, &mut subtitle_names));
                }
                _ => {}
            }
        }
        if let Some(position) = default_audio {
            tracks.audio[..=position].rotate_right(1);
        }
        Ok(tracks)
    }

    /// Whether the file needs a rendition per track rather than the single playlist.
    pub fn has_renditions(&self) -> bool {
        self.audio.len() > 1 || !self.subtitles.is_empty()
    }

    /// The media playlist of every rendition, video first.
    pub(super) fn media_playlists(&self) -> Vec<String> {
        std::iter::once(VIDEO_STEM.to_string())
            .chain((0..self.audio.len()).map(audio_stem))
            .chain((0..self.subtitles.len()).map(subtitle_stem))
            .map(|stem| playlist_of(&stem))
            .collect()
    }

    /// The media playlist of subtitle rendition `position`: its whole WebVTT file as one segment.
    pub(super) fn subtitle_playlist(&self, position: usize) -> String {
        format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:0\n\
             #EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:{:.6},\n{}\n#EXT-X-ENDLIST\n",
            self.duration_seconds.ceil() as u64,
            self.duration_seconds,
            subtitle_file(position),
        )
    }

    /// The bits per second of the video and the default audio rendition, from
    /// the sizes of the files they consist of.
    pub(super) fn bandwidth(&self, sizes: &HashMap<String, u64>) -> u64 {
        let mut stems = vec![format!("{VIDEO_STEM}_")];
        if !self.audio.is_empty() {
            stems.push(format!("{}_", audio_stem(0)));
        }
        let bytes: u64 = sizes
            .iter()
            .filter(|(name, _)| stems.iter().any(|stem| name.starts_with(stem.as_str())))
            .map(|(_, bytes)| bytes)
            .sum();
        ((bytes as f64 * 8.0 / self.duration_seconds).ceil() as u64).max(1)
    }

    /// The master playlist naming each rendition by its stored URL in `urls`.
    pub(super) fn master_playlist(
        &self,
        urls: &HashMap<String, String>,
        bandwidth: u64,
    ) -> Result<String> {
        let mut out = String::from("#EXTM3U\n#EXT-X-VERSION:7\n");
        for (position, track) in self.audio.iter().enumerate() {
            let uri = super::resolve(&playlist_of(&audio_stem(position)), urls)?;
            out.push_str(&media_tag("AUDIO", AUDIO_GROUP, track, position == 0, &uri));
        }
        for (position, track) in self.subtitles.iter().enumerate() {
            let uri = super::resolve(&playlist_of(&subtitle_stem(position)), urls)?;
            out.push_str(&media_tag("SUBTITLES", SUBTITLE_GROUP, track, false, &uri));
        }
        out.push_str(&format!("#EXT-X-STREAM-INF:BANDWIDTH={bandwidth}"));
        if let Some((width, height)) = self.resolution {
            out.push_str(&format!(",RESOLUTION={width}x{height}"));
        }
        if !self.audio.is_empty() {
            out.push_str(&format!(",AUDIO=\"{AUDIO_GROUP}\""));
        }
        if !self.subtitles.is_empty() {
            out.push_str(&format!(",SUBTITLES=\"{SUBTITLE_GROUP}\""));
        }
        out.push('\n');
        out.push_str(&super::resolve(&playlist_of(VIDEO_STEM), urls)?);
        out.push('\n');
        Ok(out)
    }
}

/// The file stem of audio rendition `position`.
pub(super) fn audio_stem(position: usize) -> String {
    format!("a{position}")
}

/// The file stem of subtitle rendition `position`.
pub(super) fn subtitle_stem(position: usize) -> String {
    format!("s{position}")
}

/// The media playlist file of the rendition named `stem`.
pub(super) fn playlist_of(stem: &str) -> String {
    format!("{stem}.m3u8")
}

/// The WebVTT file of subtitle rendition `position`.
pub(super) fn subtitle_file(position: usize) -> String {
    format!("{}.vtt", subtitle_stem(position))
}

/// The track a probed stream is, named uniquely among the names in `taken`.
fn track(stream: &ProbeStream, taken: &mut Vec<String>) -> Track {
    let language = language::bcp47(stream.tags.get("language").map_or("", String::as_str));
    let title: String = stream
        .tags
        .get("title")
        .map(|title| {
            title
                .chars()
                .filter(|c| *c != '"' && !c.is_control())
                .collect()
        })
        .unwrap_or_default();
    let base = match title.trim() {
        "" => language.clone(),
        title => title.to_string(),
    };
    let mut name = base.clone();
    let mut count = 1;
    while taken.contains(&name) {
        count += 1;
        name = format!("{base} {count}");
    }
    taken.push(name.clone());
    Track {
        index: stream.index,
        language,
        name,
    }
}

/// One `EXT-X-MEDIA` line of the master playlist.
fn media_tag(kind: &str, group: &str, track: &Track, default: bool, uri: &str) -> String {
    format!(
        "#EXT-X-MEDIA:TYPE={kind},GROUP-ID=\"{group}\",LANGUAGE=\"{}\",NAME=\"{}\",DEFAULT={},AUTOSELECT=YES,URI=\"{uri}\"\n",
        track.language,
        track.name,
        if default { "YES" } else { "NO" },
    )
}

#[cfg(test)]
mod tests;
