//! Real-ffmpeg segmenting of a video with several audio and subtitle tracks.

use anyhow::{Context as _, Result};
use async_nats::jetstream::{self, object_store};
use noolog_files::blob::{
    Blob, NatsBlob, ObjectMeta, Visibility, quota_from_max_bytes, stamped_now,
};
use noolog_files::hls::{
    AUDIO_GROUP, Ffmpeg, SUBTITLE_GROUP, SegmentSpec, Transcoder, delete_with_derived,
    segment_and_store,
};
use std::path::{Path, PathBuf};

const BASE: &str = "https://cdn.test/content/acme";
const QUOTA: i64 = 16 * 1024 * 1024;

/// The Russian line the fixture's subtitle track carries.
const SUBTITLE_LINE: &str = "Привет";

fn flag(name: &str) -> bool {
    std::env::var(name)
        .map(|v| {
            let v = v.trim().to_string();
            !(v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false"))
        })
        .unwrap_or(false)
}

async fn blob_for(tag: &str) -> Option<NatsBlob> {
    let url = std::env::var("NATS_URL").unwrap_or_else(|_| "nats://localhost:4222".into());
    let Ok(client) = async_nats::connect(&url).await else {
        assert!(
            !flag("REQUIRE_NATS"),
            "REQUIRE_NATS is set, so this test may not skip"
        );
        eprintln!("Skipping: no broker at {url}");
        return None;
    };
    let js = jetstream::new(client);
    let bucket = format!("test_hls_tracks_real_{tag}");
    let _ = js.delete_object_store(&bucket).await;
    let store = js
        .create_object_store(object_store::Config {
            bucket: bucket.clone(),
            max_bytes: QUOTA,
            storage: jetstream::stream::StorageType::File,
            num_replicas: 1,
            ..Default::default()
        })
        .await
        .expect("open the test bucket");
    Some(NatsBlob::new(
        js,
        bucket,
        store,
        quota_from_max_bytes(QUOTA),
    ))
}

/// Whether this host has ffmpeg, failing where `REQUIRE_FFMPEG` forbids a skip.
async fn have_ffmpeg() -> bool {
    if Ffmpeg::default().available().await {
        return true;
    }
    assert!(
        !flag("REQUIRE_FFMPEG"),
        "REQUIRE_FFMPEG is set, so this test may not skip: no ffmpeg on this host"
    );
    eprintln!("Skipping: no ffmpeg on this host");
    false
}

/// An eight-second H.264 video with one AAC audio track per language in
/// `languages` and, when `subtitled`, one Russian `mov_text` subtitle track.
async fn fixture(dir: &Path, languages: &[&str], subtitled: bool) -> Result<PathBuf> {
    let ffmpeg = std::env::var("FFMPEG_BIN").unwrap_or_else(|_| "ffmpeg".to_string());
    let vtt = dir.join("ru.vtt");
    tokio::fs::write(
        &vtt,
        format!("WEBVTT\n\n00:00:00.500 --> 00:00:03.000\n{SUBTITLE_LINE}\n"),
    )
    .await?;
    let out = dir.join("source.mp4");
    let mut args: Vec<String> = ["-nostdin", "-y", "-f", "lavfi", "-i"]
        .map(String::from)
        .into();
    args.push("testsrc=duration=8:size=320x240:rate=15".into());
    for (position, _) in languages.iter().enumerate() {
        args.extend(["-f".into(), "lavfi".into(), "-i".into()]);
        args.push(format!(
            "sine=frequency={}:duration=8",
            440 * (position + 1)
        ));
    }
    if subtitled {
        args.extend(["-i".into(), vtt.to_string_lossy().into_owned()]);
    }
    for input in 0..1 + languages.len() + usize::from(subtitled) {
        args.extend(["-map".into(), format!("{input}")]);
    }
    args.extend(
        [
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-c:s", "mov_text",
        ]
        .map(String::from),
    );
    for (position, language) in languages.iter().enumerate() {
        args.extend([
            format!("-metadata:s:a:{position}"),
            format!("language={language}"),
        ]);
    }
    if subtitled {
        args.extend(["-metadata:s:s:0".into(), "language=rus".into()]);
    }
    args.push(out.to_string_lossy().into_owned());
    let made = tokio::process::Command::new(&ffmpeg)
        .args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .context("run ffmpeg to build the fixture")?;
    anyhow::ensure!(
        made.success(),
        "ffmpeg could not make the fixture: {args:?}"
    );
    Ok(out)
}

fn spec(source_digest: &str) -> SegmentSpec<'_> {
    SegmentSpec {
        source_digest,
        public_base: BASE,
        uploaded_by: "agent-7",
        visibility: Visibility::Public,
        work_dir: None,
    }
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

/// The `EXT-X-MEDIA` line of the master playlist for `kind` in `language`.
fn media_line<'a>(master: &'a str, kind: &str, language: &str) -> &'a str {
    master
        .lines()
        .find(|line| {
            line.starts_with(&format!("#EXT-X-MEDIA:TYPE={kind},"))
                && line.contains(&format!("LANGUAGE=\"{language}\""))
        })
        .unwrap_or_else(|| panic!("no {kind} rendition in {language}: {master}"))
}

#[tokio::test]
async fn real_ffmpeg_segments_a_dubbed_video_into_a_rendition_per_language() -> Result<()> {
    let Some(blob) = blob_for("dubbed").await else {
        return Ok(());
    };
    if !have_ffmpeg().await {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let source = fixture(dir.path(), &["rus", "eng"], true).await?;
    let bytes = tokio::fs::read(&source).await?;
    let digest = noolog_files::sha256_hex_bytes(&bytes);
    let mut body = bytes.as_slice();
    blob.put_stream(
        &digest,
        &mut body,
        &ObjectMeta {
            digest: digest.clone(),
            filename: "dubbed.mp4".into(),
            mime: "video/mp4".into(),
            bytes: bytes.len() as u64,
            visibility: Visibility::Public,
            uploaded_by: "agent-7".into(),
            created_at: stamped_now(),
        },
    )
    .await?;

    let result = segment_and_store(&blob, &Ffmpeg::default(), &source, &spec(&digest)).await?;
    let master = read(&blob, &result.playlist).await;
    eprintln!("master playlist:\n{master}");

    let russian = media_line(&master, "AUDIO", "ru");
    assert!(russian.contains("DEFAULT=YES"), "{russian}");
    assert!(russian.contains("NAME=\"ru\""), "{russian}");
    let english = media_line(&master, "AUDIO", "en");
    assert!(english.contains("DEFAULT=NO"), "{english}");
    let subtitle = media_line(&master, "SUBTITLES", "ru");
    assert!(
        subtitle.contains(&format!("GROUP-ID=\"{SUBTITLE_GROUP}\"")),
        "{subtitle}"
    );
    assert!(
        master.contains(&format!(
            ",AUDIO=\"{AUDIO_GROUP}\",SUBTITLES=\"{SUBTITLE_GROUP}\"\n"
        )),
        "{master}"
    );

    // Every rendition's playlist and every piece it names is stored.
    let playlists = named(&master);
    assert_eq!(
        playlists.len(),
        4,
        "video, two audio and a subtitle: {master}"
    );
    let mut subtitles = 0;
    for playlist in &playlists {
        let text = read(&blob, playlist).await;
        assert!(
            text.contains("#EXT-X-ENDLIST"),
            "not a finished VOD: {text}"
        );
        let pieces = named(&text);
        assert!(!pieces.is_empty(), "a rendition names nothing: {text}");
        for piece in pieces {
            let meta = blob
                .head(&piece)
                .await
                .unwrap_or_else(|e| panic!("{piece} is not stored: {e}"));
            assert!(meta.bytes > 0, "an empty piece: {piece}");
            if meta.mime == "text/vtt" {
                let vtt = read(&blob, &piece).await;
                assert!(vtt.starts_with("WEBVTT"), "{vtt}");
                assert!(vtt.contains(SUBTITLE_LINE), "{vtt}");
                subtitles += 1;
            }
        }
    }
    assert_eq!(subtitles, 1, "one WebVTT file for the one subtitle track");

    delete_with_derived(&blob, &digest).await?;
    let left = blob.list().await?;
    assert!(left.is_empty(), "a rendition outlived its video: {left:?}");
    Ok(())
}

/// Segments through the single-playlist path only, as segmenting did before renditions.
struct SinglePlaylist(Ffmpeg);

#[async_trait::async_trait]
impl Transcoder for SinglePlaylist {
    async fn segment(&self, input: &Path, out_dir: &Path) -> Result<()> {
        self.0.segment(input, out_dir).await
    }
}

#[tokio::test]
async fn real_ffmpeg_segments_a_one_audio_video_into_the_same_single_playlist() -> Result<()> {
    let (Some(blob), Some(before)) = (blob_for("onetrack").await, blob_for("onetrackold").await)
    else {
        return Ok(());
    };
    if !have_ffmpeg().await {
        return Ok(());
    }
    let dir = tempfile::tempdir()?;
    let source = fixture(dir.path(), &["rus"], false).await?;
    let digest = noolog_files::sha256_hex_bytes(&tokio::fs::read(&source).await?);

    assert!(!Ffmpeg::default().tracks(&source).await?.has_renditions());
    let now = segment_and_store(&blob, &Ffmpeg::default(), &source, &spec(&digest)).await?;
    let then = segment_and_store(
        &before,
        &SinglePlaylist(Ffmpeg::default()),
        &source,
        &spec(&digest),
    )
    .await?;

    assert_eq!(now.playlist, then.playlist, "the playlist changed");
    let (mut a, mut b) = (now.stored.clone(), then.stored.clone());
    a.sort();
    b.sort();
    assert_eq!(a, b, "the stored objects changed");
    let playlist = read(&blob, &now.playlist).await;
    assert!(
        playlist.contains("#EXTINF"),
        "not a media playlist: {playlist}"
    );
    assert!(!playlist.contains("#EXT-X-STREAM-INF"), "{playlist}");
    Ok(())
}
