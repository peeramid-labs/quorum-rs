use super::*;
use crate::blob::{Blob as _, NatsBlob, Visibility, quota_from_max_bytes};
use crate::hls::{
    Ffmpeg, PLAYLIST_NAME, SEGMENT_SECONDS, SegmentSpec, Transcoder, delete_with_derived,
    rewrite_playlist, segment_and_store, segment_mime,
};
use async_nats::jetstream::{self, object_store};
use std::path::Path;

/// Stands in for the digest of the uploaded video the renditions derive from.
const SOURCE_DIGEST: &str = "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789";

/// What ffprobe says of a dubbed MP4: Russian recorded audio, English dub, a
/// Russian text subtitle and a picture subtitle.
const PROBE: &str = r#"{
  "streams": [
    {"index": 0, "codec_name": "h264", "codec_type": "video", "width": 320, "height": 240,
     "disposition": {"default": 1}, "tags": {"language": "und"}},
    {"index": 1, "codec_name": "aac", "codec_type": "audio",
     "disposition": {"default": 1}, "tags": {"language": "rus"}},
    {"index": 2, "codec_name": "aac", "codec_type": "audio",
     "disposition": {"default": 0}, "tags": {"language": "eng"}},
    {"index": 3, "codec_name": "mov_text", "codec_type": "subtitle",
     "disposition": {"default": 0}, "tags": {"language": "rus"}},
    {"index": 4, "codec_name": "hdmv_pgs_subtitle", "codec_type": "subtitle",
     "disposition": {"default": 0}, "tags": {"language": "eng"}}
  ],
  "format": {"duration": "8.000000"}
}"#;

fn track(index: u32, language: &str, name: &str) -> Track {
    Track {
        index,
        language: language.into(),
        name: name.into(),
    }
}

fn dubbed() -> Tracks {
    Tracks::from_probe(PROBE).expect("probe")
}

#[test]
fn a_dubbed_file_reads_as_its_audio_and_text_subtitle_tracks() {
    let tracks = dubbed();
    assert_eq!(
        tracks.audio,
        vec![track(1, "ru", "ru"), track(2, "en", "en")]
    );
    assert_eq!(tracks.subtitles, vec![track(3, "ru", "ru")]);
    assert_eq!(tracks.duration_seconds, 8.0);
    assert_eq!(tracks.resolution, Some((320, 240)));
    assert!(tracks.has_renditions());
}

#[test]
fn the_default_audio_track_comes_first_and_the_rest_keep_their_order() {
    let probe = r#"{"streams": [
        {"index": 1, "codec_type": "audio", "tags": {"language": "eng"}},
        {"index": 2, "codec_type": "audio", "tags": {"language": "zho"}},
        {"index": 3, "codec_type": "audio", "disposition": {"default": 1}, "tags": {"language": "rus"}}
    ]}"#;
    let tracks = Tracks::from_probe(probe).expect("probe");
    let order: Vec<u32> = tracks.audio.iter().map(|t| t.index).collect();
    assert_eq!(order, vec![3, 1, 2]);
}

#[test]
fn without_a_default_flag_the_first_audio_track_stays_first() {
    let probe = r#"{"streams": [
        {"index": 1, "codec_type": "audio", "tags": {"language": "rus"}},
        {"index": 2, "codec_type": "audio", "tags": {"language": "eng"}}
    ]}"#;
    let order: Vec<u32> = Tracks::from_probe(probe)
        .expect("probe")
        .audio
        .iter()
        .map(|t| t.index)
        .collect();
    assert_eq!(order, vec![1, 2]);
}

#[test]
fn an_untagged_track_is_undetermined_and_same_language_tracks_stay_distinct() {
    let probe = r#"{"streams": [
        {"index": 1, "codec_type": "audio"},
        {"index": 2, "codec_type": "audio", "tags": {"language": "  "}},
        {"index": 3, "codec_type": "audio", "tags": {"language": "eng"}},
        {"index": 4, "codec_type": "audio", "tags": {"language": "eng"}},
        {"index": 5, "codec_type": "audio", "tags": {"language": "en\"g"}}
    ]}"#;
    let tracks = Tracks::from_probe(probe).expect("probe");
    let und = UNDETERMINED_LANGUAGE;
    assert_eq!(
        tracks.audio,
        vec![
            track(1, und, und),
            track(2, und, &format!("{und} 2")),
            track(3, "en", "en"),
            track(4, "en", "en 2"),
            track(5, und, &format!("{und} 3")),
        ]
    );
}

#[test]
fn a_track_title_names_it_without_the_characters_a_playlist_cannot_quote() {
    let probe = r#"{"streams": [
        {"index": 1, "codec_type": "audio", "tags": {"language": "eng", "title": "English \"dub\"\n"}},
        {"index": 2, "codec_type": "audio", "tags": {"language": "eng", "title": "English dub"}}
    ]}"#;
    let tracks = Tracks::from_probe(probe).expect("probe");
    assert_eq!(tracks.audio[0].name, "English dub");
    assert_eq!(tracks.audio[1].name, "English dub 2");
}

#[test]
fn one_audio_track_and_no_subtitle_keeps_the_single_playlist() {
    let probe = r#"{"streams": [
        {"index": 0, "codec_type": "video", "width": 2, "height": 2},
        {"index": 1, "codec_type": "audio", "tags": {"language": "rus"}},
        {"index": 2, "codec_type": "subtitle", "codec_name": "dvd_subtitle"}
    ], "format": {"duration": "N/A"}}"#;
    let tracks = Tracks::from_probe(probe).expect("probe");
    assert!(!tracks.has_renditions());
    assert_eq!(tracks.duration_seconds, 0.0);
    assert!(!Tracks::default().has_renditions());
}

#[test]
fn unreadable_probe_output_is_an_error() {
    assert!(Tracks::from_probe("not json").is_err());
}

fn stored_urls(names: &[String]) -> HashMap<String, String> {
    names
        .iter()
        .map(|name| (name.clone(), format!("https://cdn.test/{name}")))
        .collect()
}

#[test]
fn the_master_playlist_names_each_rendition_by_language_with_the_recorded_audio_default() {
    let tracks = dubbed();
    let master = tracks
        .master_playlist(&stored_urls(&tracks.media_playlists()), 4_000)
        .expect("master");
    let a = AUDIO_GROUP;
    let s = SUBTITLE_GROUP;
    assert_eq!(
        master,
        format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"{a}\",LANGUAGE=\"ru\",NAME=\"ru\",DEFAULT=YES,AUTOSELECT=YES,URI=\"https://cdn.test/a0.m3u8\"\n\
             #EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"{a}\",LANGUAGE=\"en\",NAME=\"en\",DEFAULT=NO,AUTOSELECT=YES,URI=\"https://cdn.test/a1.m3u8\"\n\
             #EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID=\"{s}\",LANGUAGE=\"ru\",NAME=\"ru\",DEFAULT=NO,AUTOSELECT=YES,URI=\"https://cdn.test/s0.m3u8\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=4000,RESOLUTION=320x240,AUDIO=\"{a}\",SUBTITLES=\"{s}\"\n\
             https://cdn.test/v.m3u8\n"
        )
    );
}

#[test]
fn a_master_playlist_without_audio_names_no_audio_group() {
    let tracks = Tracks {
        subtitles: vec![track(1, "eng", "eng")],
        duration_seconds: 2.0,
        ..Tracks::default()
    };
    let master = tracks
        .master_playlist(&stored_urls(&tracks.media_playlists()), 1)
        .expect("master");
    assert!(
        master.contains("#EXT-X-STREAM-INF:BANDWIDTH=1,SUBTITLES="),
        "{master}"
    );
    assert!(!master.contains("AUDIO"), "{master}");
}

#[test]
fn a_master_playlist_naming_an_unstored_rendition_is_an_error() {
    let tracks = dubbed();
    let mut urls = stored_urls(&tracks.media_playlists());
    urls.remove("a1.m3u8");
    let err = tracks.master_playlist(&urls, 1).expect_err("dangling");
    assert!(err.to_string().contains("a1.m3u8"), "{err}");
}

#[test]
fn every_rendition_has_its_own_media_playlist() {
    assert_eq!(
        dubbed().media_playlists(),
        vec!["v.m3u8", "a0.m3u8", "a1.m3u8", "s0.m3u8"]
    );
}

#[test]
fn a_subtitle_playlist_is_its_whole_webvtt_file_as_one_segment() {
    let tracks = Tracks {
        subtitles: vec![track(3, "rus", "rus")],
        duration_seconds: 7.25,
        ..Tracks::default()
    };
    let playlist = tracks.subtitle_playlist(0);
    assert!(playlist.contains("#EXT-X-TARGETDURATION:8\n"), "{playlist}");
    assert!(
        playlist.contains("#EXTINF:7.250000,\ns0.vtt\n"),
        "{playlist}"
    );
    assert!(playlist.contains("#EXT-X-PLAYLIST-TYPE:VOD"), "{playlist}");
    assert!(playlist.ends_with("#EXT-X-ENDLIST\n"), "{playlist}");
    let rewritten = rewrite_playlist(
        &playlist,
        &HashMap::from([("s0.vtt".to_string(), "https://cdn.test/x".to_string())]),
    )
    .expect("rewritten");
    assert!(rewritten.contains("\nhttps://cdn.test/x\n"), "{rewritten}");
}

#[test]
fn bandwidth_counts_the_video_and_the_default_audio_only() {
    let tracks = dubbed();
    let sizes = HashMap::from([
        ("v_init.mp4".to_string(), 1_000_u64),
        ("v_0.m4s".to_string(), 3_000),
        ("a0_init.mp4".to_string(), 500),
        ("a0_0.m4s".to_string(), 500),
        ("a1_0.m4s".to_string(), 90_000),
        ("s0.vtt".to_string(), 90_000),
    ]);
    let bits = (1_000 + 3_000 + 500 + 500) * 8;
    assert_eq!(
        tracks.bandwidth(&sizes),
        (bits as f64 / tracks.duration_seconds).ceil() as u64
    );
}

#[test]
fn ffmpeg_copies_each_track_into_its_own_rendition_in_one_run() {
    let tracks = dubbed();
    let args = Ffmpeg::track_args(Path::new("/spool/in.mp4"), Path::new("/spool/out"), &tracks);
    let joined = args.join(" ");
    assert!(joined.starts_with("-nostdin -y -protocol_whitelist file -i /spool/in.mp4 "));
    assert_eq!(
        joined.matches("-c copy -f hls").count(),
        1 + tracks.audio.len(),
        "{joined}"
    );
    assert_eq!(
        joined
            .matches(&format!("-hls_time {SEGMENT_SECONDS}"))
            .count(),
        1 + tracks.audio.len()
    );
    for (stream, stem) in [("0:v:0", "v"), ("0:1", "a0"), ("0:2", "a1")] {
        assert!(
            joined.contains(&format!(
                "-map {stream} -c copy -f hls -hls_time {SEGMENT_SECONDS} -hls_playlist_type vod \
                 -hls_segment_type fmp4 -hls_flags independent_segments \
                 -hls_fmp4_init_filename {stem}_init.mp4 \
                 -hls_segment_filename /spool/out/{stem}_%d.m4s /spool/out/{stem}.m3u8"
            )),
            "{joined}"
        );
    }
    assert!(
        joined.ends_with("-map 0:3 -c:s webvtt -f webvtt /spool/out/s0.vtt"),
        "{joined}"
    );
    assert!(
        !joined.contains("0:4"),
        "a picture subtitle was mapped: {joined}"
    );
}

#[test]
fn ffprobe_reads_only_the_spooled_file_and_answers_in_json() {
    let joined = Ffmpeg::probe_args(Path::new("/spool/in.mp4")).join(" ");
    assert!(joined.contains("-protocol_whitelist file"), "{joined}");
    assert!(joined.contains("-of json"), "{joined}");
    assert!(joined.contains("stream_tags=language,title"), "{joined}");
    assert!(joined.ends_with("/spool/in.mp4"), "{joined}");
}

#[test]
fn ffprobe_is_found_beside_ffmpeg() {
    let at = |binary: &str| {
        Ffmpeg {
            binary: binary.into(),
        }
        .probe_binary()
    };
    assert_eq!(at("/opt/bin/ffmpeg"), "/opt/bin/ffprobe");
    assert_eq!(at("ffmpeg"), "ffprobe");
    assert_eq!(at("/opt/bin/avconv"), "ffprobe");
}

#[tokio::test]
async fn a_file_ffprobe_cannot_read_is_an_error() {
    let junk = tempfile::NamedTempFile::new().expect("junk");
    tokio::fs::write(junk.path(), "not a video")
        .await
        .expect("write");
    let err = Ffmpeg::default()
        .tracks(junk.path())
        .await
        .expect_err("not a video");
    assert!(format!("{err:#}").contains("ffprobe"), "{err:#}");
}

#[tokio::test]
async fn a_host_without_ffprobe_is_an_error() {
    let err = Ffmpeg {
        binary: "/nonexistent/ffmpeg".into(),
    }
    .tracks(Path::new("/spool/in.mp4"))
    .await
    .expect_err("no ffprobe");
    assert!(err.to_string().contains("run ffprobe"), "{err:#}");
}

#[test]
fn a_subtitle_file_is_served_as_webvtt() {
    assert_eq!(segment_mime("s0.vtt"), "text/vtt");
}

/// A transcoder that writes fixture renditions for the dubbed tracks, so the
/// pipeline around them is testable without ffmpeg.
struct FakeRenditions {
    files: Vec<(&'static str, &'static str)>,
}

const VIDEO_PLAYLIST: &str = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-MAP:URI=\"v_init.mp4\"\n\
                              #EXTINF:6.0,\nv_0.m4s\n#EXTINF:2.0,\nv_1.m4s\n#EXT-X-ENDLIST\n";

impl FakeRenditions {
    fn ok() -> Self {
        Self {
            files: vec![
                ("v_init.mp4", "video init"),
                ("v_0.m4s", "video one"),
                ("v_1.m4s", "video two"),
                ("v.m3u8", VIDEO_PLAYLIST),
                ("a0_init.mp4", "russian init"),
                ("a0_0.m4s", "russian"),
                (
                    "a0.m3u8",
                    "#EXTM3U\n#EXT-X-MAP:URI=\"a0_init.mp4\"\n#EXTINF:8.0,\na0_0.m4s\n#EXT-X-ENDLIST\n",
                ),
                ("a1_init.mp4", "english init"),
                ("a1_0.m4s", "english"),
                (
                    "a1.m3u8",
                    "#EXTM3U\n#EXT-X-MAP:URI=\"a1_init.mp4\"\n#EXTINF:8.0,\na1_0.m4s\n#EXT-X-ENDLIST\n",
                ),
                ("s0.vtt", "WEBVTT\n\n00:00.500 --> 00:03.000\nПривет\n"),
            ],
        }
    }
}

#[async_trait::async_trait]
impl Transcoder for FakeRenditions {
    async fn segment(&self, _: &Path, _: &Path) -> Result<()> {
        anyhow::bail!("a dubbed video must not take the single-playlist path")
    }

    async fn tracks(&self, _: &Path) -> Result<Tracks> {
        Ok(dubbed())
    }

    async fn segment_tracks(&self, _: &Path, out_dir: &Path, tracks: &Tracks) -> Result<()> {
        for (name, body) in &self.files {
            tokio::fs::write(out_dir.join(name), body).await?;
        }
        if self.files.iter().any(|(name, _)| *name == "s0.vtt") {
            tokio::fs::write(out_dir.join("s0.m3u8"), tracks.subtitle_playlist(0)).await?;
        }
        Ok(())
    }
}

/// A transcoder with only the required methods, which reads as no tracks.
struct SegmentsOnly;

#[async_trait::async_trait]
impl Transcoder for SegmentsOnly {
    async fn segment(&self, _: &Path, _: &Path) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_transcoder_without_tracks_reads_none_and_makes_no_renditions() {
    let tracks = SegmentsOnly.tracks(Path::new("in")).await.expect("tracks");
    assert_eq!(tracks, Tracks::default());
    let err = SegmentsOnly
        .segment_tracks(Path::new("in"), Path::new("out"), &dubbed())
        .await
        .expect_err("no renditions");
    assert!(err.to_string().contains("no renditions"), "{err}");
}

const BASE: &str = "https://cdn.test/content/acme";

fn spec() -> SegmentSpec<'static> {
    SegmentSpec {
        source_digest: SOURCE_DIGEST,
        public_base: BASE,
        uploaded_by: "agent-7",
        visibility: Visibility::Public,
        work_dir: None,
    }
}

async fn blob_for(tag: &str) -> Option<NatsBlob> {
    let quota = 4 * 1024 * 1024;
    let url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".into());
    let js: jetstream::Context = jetstream::new(async_nats::connect(&url).await.ok()?);
    let bucket = format!("test_hls_tracks_{tag}");
    let _ = js.delete_object_store(&bucket).await;
    let store = crate::object_bucket(
        &js,
        object_store::Config {
            bucket: bucket.clone(),
            max_bytes: quota,
            storage: jetstream::stream::StorageType::File,
            num_replicas: 1,
            ..Default::default()
        },
    )
    .await
    .expect("open the test bucket");
    Some(NatsBlob::new(
        js,
        bucket,
        store,
        quota_from_max_bytes(quota),
    ))
}

fn require_broker(reason: &str) {
    let required = std::env::var("REQUIRE_NATS")
        .map(|v| {
            let v = v.trim().to_string();
            !(v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false"))
        })
        .unwrap_or(false);
    assert!(
        !required,
        "REQUIRE_NATS is set, so this test may not skip: {reason}"
    );
    eprintln!("Skipping: {reason}");
}

async fn read(blob: &NatsBlob, digest: &str) -> String {
    let meta = blob.head(digest).await.expect("stored");
    let (bytes, _) = blob.get_range(digest, 0, meta.bytes).await.expect("read");
    String::from_utf8(bytes).expect("utf8")
}

/// The digests a playlist's text names under [`BASE`].
fn named(text: &str) -> Vec<String> {
    text.split(&format!("{BASE}/"))
        .skip(1)
        .map(|tail| tail.chars().take_while(char::is_ascii_hexdigit).collect())
        .collect()
}

#[tokio::test]
async fn a_dubbed_video_is_stored_as_renditions_behind_a_master_playlist() {
    let Some(blob) = blob_for("renditions").await else {
        require_broker("storing renditions needs a broker");
        return;
    };
    let source = tempfile::NamedTempFile::new().expect("source");
    let mut body: &[u8] = b"the video";
    blob.put_stream(
        SOURCE_DIGEST,
        &mut body,
        &crate::blob::ObjectMeta {
            digest: SOURCE_DIGEST.into(),
            filename: "clip.mp4".into(),
            mime: "video/mp4".into(),
            bytes: 9,
            visibility: Visibility::Public,
            uploaded_by: "agent-7".into(),
            created_at: crate::blob::stamped_now(),
        },
    )
    .await
    .expect("source stored");
    let result = segment_and_store(&blob, &FakeRenditions::ok(), source.path(), &spec())
        .await
        .expect("segmented");

    // Eight pieces, four media playlists and the master.
    assert_eq!(result.stored.len(), 8 + 4 + 1);
    let master_meta = blob.head(&result.playlist).await.expect("master stored");
    assert_eq!(
        master_meta.filename,
        format!(
            "{}{PLAYLIST_NAME}",
            crate::hls::derived_prefix(SOURCE_DIGEST)
        )
    );
    let master = read(&blob, &result.playlist).await;
    assert!(
        master.contains("LANGUAGE=\"ru\",NAME=\"ru\",DEFAULT=YES"),
        "{master}"
    );
    assert!(
        master.contains("LANGUAGE=\"en\",NAME=\"en\",DEFAULT=NO"),
        "{master}"
    );
    assert!(master.contains("TYPE=SUBTITLES"), "{master}");

    let playlists = named(&master);
    assert_eq!(playlists.len(), 4, "{master}");
    for playlist in playlists {
        let text = read(&blob, &playlist).await;
        let pieces = named(&text);
        assert!(!pieces.is_empty(), "a media playlist names nothing: {text}");
        for piece in pieces {
            assert!(blob.head(&piece).await.is_ok(), "{piece} is not stored");
        }
    }

    delete_with_derived(&blob, SOURCE_DIGEST)
        .await
        .expect("delete the video");
    let left = blob.list().await.expect("list");
    assert!(left.is_empty(), "a rendition outlived its video: {left:?}");
}

#[tokio::test]
async fn a_missing_media_playlist_stores_nothing() {
    let Some(blob) = blob_for("missingrendition").await else {
        require_broker("the missing-rendition check needs a broker");
        return;
    };
    let source = tempfile::NamedTempFile::new().expect("source");
    let mut fake = FakeRenditions::ok();
    fake.files.retain(|(name, _)| *name != "a1.m3u8");
    let err = segment_and_store(&blob, &fake, source.path(), &spec())
        .await
        .expect_err("a rendition is missing");
    assert!(err.to_string().contains("a1.m3u8"), "{err}");
    assert!(blob.list().await.expect("list").is_empty());
}

#[tokio::test]
async fn a_media_playlist_naming_an_unstored_piece_stores_nothing() {
    let Some(blob) = blob_for("danglingrendition").await else {
        require_broker("the dangling-rendition check needs a broker");
        return;
    };
    let source = tempfile::NamedTempFile::new().expect("source");
    let mut fake = FakeRenditions::ok();
    fake.files.retain(|(name, _)| *name != "a1_0.m4s");
    let err = segment_and_store(&blob, &fake, source.path(), &spec())
        .await
        .expect_err("a dangling piece");
    assert!(format!("{err:#}").contains("a1_0.m4s"), "{err:#}");
    assert!(
        blob.list().await.expect("list").is_empty(),
        "the pieces already stored must be removed again"
    );
}

#[tokio::test]
async fn a_dubbed_video_without_a_duration_is_refused_before_transcoding() {
    struct Timeless;
    #[async_trait::async_trait]
    impl Transcoder for Timeless {
        async fn segment(&self, _: &Path, _: &Path) -> Result<()> {
            Ok(())
        }
        async fn tracks(&self, _: &Path) -> Result<Tracks> {
            Ok(Tracks {
                duration_seconds: 0.0,
                ..dubbed()
            })
        }
        async fn segment_tracks(&self, _: &Path, _: &Path, _: &Tracks) -> Result<()> {
            anyhow::bail!("transcoded although the duration is unknown")
        }
    }
    let Some(blob) = blob_for("timeless").await else {
        require_broker("the duration check needs a broker");
        return;
    };
    let source = tempfile::NamedTempFile::new().expect("source");
    let err = segment_and_store(&blob, &Timeless, source.path(), &spec())
        .await
        .expect_err("no duration");
    assert!(err.to_string().contains("duration"), "{err}");
}
