//! Photos, audio and video: metadata as text (EXIF, tags), plus the image itself,
//! keyframes and audio windows when the model's projector embeds images and audio.

use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;

use exif::{In, Tag, Value};
use lily::embeddinggemma2::media::ImageLimits;

use super::{
    DECODE_LIMIT, PROBE_LIMIT, Piece, RENDER_LIMIT, file_name, lasting, media_piece, mmss,
    render_once, run_tool, thumbs_dir,
};
use crate::index::embed::{self, Modality, Part};

const FRAME_EVERY_S: usize = 10;
const MAX_FRAMES: usize = 360;
const AUDIO_RATE: usize = 16_000;
const AUDIO_WINDOW_S: usize = 30;
const AUDIO_HOP_S: usize = 25;
// shortcut: decodes the first 20 min into RAM (~77 MB); stream windows from ffmpeg for longer recordings.
const MAX_AUDIO_S: usize = 20 * 60;

pub fn image(path: &Path) -> Vec<Piece> {
    let mut out = Vec::new();
    if embed::supports(Modality::Image) && decodable(path) && !oversized(path) {
        out.push(media_piece(path, "image".into(), Part::Image(path.into())));
    }
    out.push(info(path, exif_text(path)));
    out
}

pub fn audio_file(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let mut out = Vec::new();
    if embed::supports(Modality::Audio) {
        out.extend(audio(path)?);
    }
    out.push(info(path, tags(path)?));
    Ok(out)
}

pub fn video(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let mut out = Vec::new();
    if embed::supports(Modality::Image) {
        out.extend(what_can_be_read(frames(path))?); // HEVC has no decoder on stock Aurora
    }
    if embed::supports(Modality::Audio) {
        out.extend(what_can_be_read(audio(path))?); // silent videos have no audio stream
    }
    out.push(info(path, tags(path)?));
    Ok(out)
}

/// A video keeps what can be read of it. But where the machine is why (a tool missing, hung or
/// cut short, a disk error) the file fails, to be tried again.
fn what_can_be_read(res: anyhow::Result<Vec<Piece>>) -> anyhow::Result<Vec<Piece>> {
    match res {
        Err(e) if !lasting(&e) => Err(e),
        res => Ok(res.unwrap_or_default()),
    }
}

/// HEIC is HEVC inside, which stock Aurora's ffmpeg can't decode; it keeps its metadata piece.
pub(super) fn decodable(path: &Path) -> bool {
    super::ext(path) != "heic"
}

/// Over lily's source-pixel limit (200 MP phone shots), read from the header only.
fn oversized(path: &Path) -> bool {
    image::image_dimensions(path)
        .is_ok_and(|(w, h)| u64::from(w) * u64::from(h) > ImageLimits::default().max_source_pixels)
}

/// The metadata as one text piece; just the file name when there is none.
fn info(path: &Path, meta: String) -> Piece {
    Piece {
        loc: "info".into(),
        text: if meta.is_empty() {
            file_name(path)
        } else {
            meta
        },
        media: None,
    }
}

/// Date, camera, lens and GPS from the EXIF block, without decoding the image.
fn exif_text(path: &Path) -> String {
    let Ok(file) = std::fs::File::open(path) else {
        return String::new();
    };
    let Ok(exif) = exif::Reader::new().read_from_container(&mut BufReader::new(file)) else {
        return String::new();
    };
    let field = |tag| exif.get_field(tag, In::PRIMARY).map(|f| &f.value);
    let ascii = |tag| match field(tag)? {
        Value::Ascii(v) => Some(
            String::from_utf8_lossy(v.first()?)
                .trim_matches(['\0', ' '])
                .to_string(),
        )
        .filter(|s| !s.is_empty()),
        _ => None,
    };
    let degrees = |tag, ref_tag| match field(tag)? {
        Value::Rational(v) if v.len() == 3 => Some(format!(
            "{:.4} {}",
            v[0].to_f64() + v[1].to_f64() / 60. + v[2].to_f64() / 3600.,
            ascii(ref_tag)?
        )),
        _ => None,
    };
    let mut lines = Vec::new();
    if let Some(d) = ascii(Tag::DateTimeOriginal).or_else(|| ascii(Tag::DateTime)) {
        // "2024:05:12 14:03:00" -> "2024-05-12 14:03"
        let d = d.replacen(':', "-", 2);
        lines.push(format!("Photo taken {}", d.get(..16).unwrap_or(&d)));
    }
    let model = ascii(Tag::Model);
    let camera = match (ascii(Tag::Make), model) {
        // Most models already name the brand: "NIKON CORPORATION" + "NIKON D610".
        (Some(make), Some(model)) if !model.starts_with(make.split(' ').next().unwrap_or("")) => {
            Some(format!("{make} {model}"))
        }
        (make, model) => model.or(make),
    };
    lines.extend(camera.map(|c| format!("Camera {c}")));
    lines.extend(ascii(Tag::LensModel).map(|l| format!("Lens {l}")));
    if let (Some(lat), Some(lon)) = (
        degrees(Tag::GPSLatitude, Tag::GPSLatitudeRef),
        degrees(Tag::GPSLongitude, Tag::GPSLongitudeRef),
    ) {
        lines.push(format!("GPS {lat} {lon}"));
    }
    lines.extend(ascii(Tag::ImageDescription));
    lines.join("\n")
}

/// Title, artist, album and similar tags, read by ffprobe from the container (no decoding).
/// Only an ffprobe that hung or was cut short is an error.
fn tags(path: &Path) -> io::Result<String> {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration:format_tags:stream_tags",
        "-of",
        "json",
    ])
    .arg(path);
    match run_tool(&mut cmd, PROBE_LIMIT) {
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            Err(e)
        }
        out => Ok(out.map(|o| tags_text(&o.stdout)).unwrap_or_default()),
    }
}

fn tags_text(json: &[u8]) -> String {
    let v: serde_json::Value = serde_json::from_slice(json).unwrap_or_default();
    // Ogg and Opus keep their tags on the stream, everything else on the container.
    let maps = std::iter::once(&v["format"]["tags"]).chain(
        v["streams"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|s| &s["tags"]),
    );
    let mut lines = Vec::new();
    for (key, val) in maps.filter_map(|m| m.as_object()).flatten() {
        let label = match key.to_ascii_lowercase().as_str() {
            "title" => "Title",
            "artist" | "album_artist" => "Artist",
            "album" => "Album",
            "composer" => "Composer",
            "genre" => "Genre",
            "date" | "year" | "creation_time" => "Date",
            "comment" | "description" | "synopsis" => "Comment",
            "show" => "Show",
            "location" | "com.apple.quicktime.location.iso6709" => "Location",
            "com.apple.quicktime.model" | "com.android.model" => "Camera",
            _ => continue,
        };
        let line = format!("{label}: {}", val.as_str().unwrap_or_default().trim());
        if !line.ends_with(": ") && !lines.contains(&line) {
            lines.push(line);
        }
    }
    if let Some(secs) = v["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse::<f64>().ok())
    {
        lines.push(format!("Duration: {}", mmss(secs as usize)));
    }
    lines.join("\n")
}

/// The length of a recording, from its container header.
pub(super) fn duration(path: &Path) -> Option<usize> {
    let mut cmd = Command::new("ffprobe");
    cmd.args([
        "-v",
        "error",
        "-show_entries",
        "format=duration",
        "-of",
        "csv=p=0",
    ])
    .arg(path);
    let out = run_tool(&mut cmd, PROBE_LIMIT).ok()?;
    let secs: f64 = String::from_utf8_lossy(&out.stdout).trim().parse().ok()?;
    Some(secs as usize)
}

/// One frame for the preview at `secs`, cached.
pub fn render_frame(path: &Path, secs: usize) -> anyhow::Result<PathBuf> {
    let jpg = thumbs_dir(path).join(format!("t{secs}.jpg"));
    if !jpg.exists() {
        std::fs::create_dir_all(jpg.parent().unwrap())?;
        render_once(path, &jpg, || {
            let mut cmd = Command::new("ffmpeg");
            cmd.args(["-v", "error", "-y", "-ss", &secs.to_string(), "-i"])
                .arg(path)
                .args(["-frames:v", "1", "-vf", "scale=768:-2"])
                .arg(&jpg);
            let res = run_tool(&mut cmd, PROBE_LIMIT);
            let ok = res.as_ref().is_ok_and(|o| o.status.success()) && jpg.exists();
            if !ok {
                // A killed run can leave half a picture, which would then count as cached.
                let _ = std::fs::remove_file(&jpg);
            }
            res?;
            anyhow::ensure!(ok, "ffmpeg found no frame at {secs}s");
            Ok(())
        })?;
    }
    Ok(jpg)
}

/// One frame every `FRAME_EVERY_S` seconds. Only keyframes are decoded; the fps filter picks
/// the latest one at or before each mark (`round=up`; the default yields nothing under 5 s). `-discard` drops the other
/// packets in the demuxer (mp4/mov: ~25x less CPU), `-skip_frame` in native decoders.
/// shortcut: Matroska/WebM ignore `-discard` and Aurora's libopenh264/libvpx ignore `-skip_frame`,
/// so those still decode every frame; seek per mark with `-ss` before `-i` if mkv libraries matter.
fn frames(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let dir = thumbs_dir(path);
    std::fs::create_dir_all(&dir)?;
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-v",
        "error",
        "-y",
        "-discard",
        "nokey",
        "-skip_frame",
        "nokey",
        "-i",
    ])
    .arg(path)
    .args([
        "-vf",
        &format!("fps=1/{FRAME_EVERY_S}:round=up,scale=768:-2"),
        "-frames:v",
        &MAX_FRAMES.to_string(),
    ])
    .arg(dir.join("f%05d.jpg"));
    let ok = run_tool(&mut cmd, RENDER_LIMIT)?.status.success();
    anyhow::ensure!(ok, "ffmpeg couldn't read frames");
    let mut out = Vec::new();
    for k in 1..=MAX_FRAMES {
        let src = dir.join(format!("f{k:05}.jpg"));
        if !src.exists() {
            break;
        }
        // Rename to the timestamp so the preview finds it from the hit's `loc`.
        let secs = (k - 1) * FRAME_EVERY_S;
        let dst = dir.join(format!("t{secs}.jpg"));
        std::fs::rename(&src, &dst)?;
        out.push(media_piece(path, mmss(secs), Part::Image(dst)));
    }
    Ok(out)
}

/// 30 s windows every 25 s, decoded to 16 kHz mono by ffmpeg.
fn audio(path: &Path) -> anyhow::Result<Vec<Piece>> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-v", "error", "-i"]).arg(path).args([
        "-t",
        &MAX_AUDIO_S.to_string(),
        "-vn",
        "-f",
        "f32le",
        "-ac",
        "1",
        "-ar",
        &AUDIO_RATE.to_string(),
        "-",
    ]);
    let out = run_tool(&mut cmd, DECODE_LIMIT)?;
    anyhow::ensure!(
        out.status.success() && !out.stdout.is_empty(),
        "ffmpeg couldn't decode audio"
    );
    let chunks = out.stdout.as_chunks::<4>().0;
    Ok(audio_ranges(chunks.len())
        .into_iter()
        .map(|(start_sec, start, end)| {
            let window = chunks[start..end]
                .iter()
                .map(|b| f32::from_le_bytes(*b))
                .collect();
            media_piece(path, mmss(start_sec), Part::Audio(window))
        })
        .collect())
}

fn audio_ranges(sample_len: usize) -> Vec<(usize, usize, usize)> {
    let (win, hop) = (AUDIO_WINDOW_S * AUDIO_RATE, AUDIO_HOP_S * AUDIO_RATE);
    let mut out = Vec::new();
    let mut start = 0;
    loop {
        let end = (start + win).min(sample_len);
        out.push((start / AUDIO_RATE, start, end));
        if end == sample_len || sample_len - (start + hop) < hop / 2 {
            if end < sample_len {
                out.last_mut().unwrap().2 = sample_len;
            }
            break;
        }
        start += hop;
    }
    out
}

/// (start second, samples) windows; a short tail joins the window before it.
#[cfg(test)]
fn audio_windows(samples: &[f32]) -> Vec<(usize, &[f32])> {
    audio_ranges(samples.len())
        .into_iter()
        .map(|(sec, start, end)| (sec, &samples[start..end]))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_windows_overlap_and_absorb_the_tail() {
        let r = AUDIO_RATE;
        assert_eq!(
            audio_windows(&vec![0.; 10 * r]).len(),
            1,
            "short clip is one window"
        );
        let sixty = vec![0.; 60 * r];
        let w = audio_windows(&sixty);
        let starts: Vec<usize> = w.iter().map(|x| x.0).collect();
        assert_eq!(starts, [0, 25]);
        assert_eq!(w[1].1.len(), 35 * r, "the 5 s tail joins the last window");
        let seventy = vec![0.; 70 * r];
        let w = audio_windows(&seventy);
        assert_eq!(w.iter().map(|x| x.0).collect::<Vec<_>>(), [0, 25, 50]);
        assert_eq!(
            w.iter().map(|x| x.1.len()).sum::<usize>(),
            (30 + 30 + 20) * r
        );
    }

    #[test]
    fn a_video_shrugs_off_failures_but_not_a_hung_tool() {
        for kind in [io::ErrorKind::TimedOut, io::ErrorKind::NotFound] {
            assert!(what_can_be_read(Err(io::Error::from(kind).into())).is_err());
        }
        let no_decoder = what_can_be_read(Err(anyhow::anyhow!("no decoder")));
        assert!(no_decoder.unwrap().is_empty());
    }

    #[test]
    fn oversized_images_are_spotted_from_the_header() {
        let path = std::env::temp_dir().join(format!("wg-huge-{}.bmp", std::process::id()));
        // A 54-byte BMP header claiming 20000x10000, with no pixel data.
        let mut bmp = vec![0u8; 54];
        bmp[..2].copy_from_slice(b"BM");
        for (at, v) in [(10, 54u32), (14, 40), (18, 20_000), (22, 10_000)] {
            bmp[at..at + 4].copy_from_slice(&v.to_le_bytes());
        }
        bmp[26] = 1;
        bmp[28] = 24;
        std::fs::write(&path, bmp).unwrap();
        let huge = oversized(&path);
        std::fs::remove_file(&path).unwrap();
        assert!(huge);
        assert!(!oversized(Path::new("/nonexistent.png")));
    }

    #[test]
    fn ffprobe_tags_become_text() {
        let json = br#"{"streams":[{"tags":{"ARTIST":"Nina Simone","language":"eng"}}],
            "format":{"duration":"185.4","tags":{"title":"Feeling Good","artist":"Nina Simone","encoder":"x"}}}"#;
        assert_eq!(
            tags_text(json),
            "Title: Feeling Good\nArtist: Nina Simone\nDuration: 03:05"
        );
        assert_eq!(tags_text(b"not json"), "");
    }

    #[test]
    fn exif_date_camera_and_gps_become_text() {
        use exif::{Field, Rational};
        let ascii = |tag, s: &str| Field {
            tag,
            ifd_num: In::PRIMARY,
            value: Value::Ascii(vec![s.as_bytes().to_vec()]),
        };
        let dms = |tag, d, m, s| Field {
            tag,
            ifd_num: In::PRIMARY,
            value: Value::Rational(vec![
                Rational::from((d, 1)),
                Rational::from((m, 1)),
                Rational::from((s, 1)),
            ]),
        };
        let fields = [
            ascii(Tag::Make, "Apple"),
            ascii(Tag::Model, "iPhone 15"),
            ascii(Tag::DateTimeOriginal, "2024:05:12 14:03:27"),
            ascii(Tag::GPSLatitudeRef, "N"),
            dms(Tag::GPSLatitude, 40, 42, 36),
            ascii(Tag::GPSLongitudeRef, "W"),
            dms(Tag::GPSLongitude, 74, 0, 0),
        ];
        let mut w = exif::experimental::Writer::new();
        for f in &fields {
            w.push_field(f);
        }
        let mut tiff = std::io::Cursor::new(Vec::new());
        w.write(&mut tiff, false).unwrap();
        let path = std::env::temp_dir().join(format!("wg-exif-{}.tiff", std::process::id()));
        std::fs::write(&path, tiff.into_inner()).unwrap();
        let text = exif_text(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            text,
            "Photo taken 2024-05-12 14:03\nCamera Apple iPhone 15\nGPS 40.7100 N 74.0000 W"
        );
    }
}
