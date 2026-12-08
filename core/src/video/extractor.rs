use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::thread;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::imaging::types::{ColorSpace, Frame, FrameSequence, FrameSource};

#[derive(Deserialize)]
struct ProbeOutput {
    #[serde(default)]
    streams: Vec<VideoStream>,
}

#[derive(Deserialize)]
struct VideoStream {
    width: u32,
    height: u32,
    avg_frame_rate: Option<String>,
}

/// Load all frames from a video file using ffprobe and ffmpeg on PATH.
pub fn load_video(path: &str) -> Result<FrameSequence> {
    // Pass a local path even if the filename starts with '-' or contains ':'.
    let input = std::path::absolute(path).with_context(|| format!("invalid video path: {path}"))?;
    let probe = Command::new(resolve_binary("ffprobe"))
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate",
            "-of",
            "json",
        ])
        .arg(&input)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| command_error("ffprobe", error))?;
    check_status("ffprobe", path, probe.status, &probe.stderr)?;
    let stream = parse_probe(&probe.stdout)
        .with_context(|| format!("invalid ffprobe metadata for video: {path}"))?;
    let fps = stream.avg_frame_rate.as_deref().and_then(parse_frame_rate);
    let frames = decode_video(&input, path, &stream)?;
    ensure!(!frames.is_empty(), "ffmpeg decoded 0 frames from {path}");

    tracing::info!(
        width = stream.width,
        height = stream.height,
        frames = frames.len(),
        ?fps,
        "loaded video"
    );
    Ok(FrameSequence { frames, fps })
}

fn parse_probe(json: &[u8]) -> Result<VideoStream> {
    let probe: ProbeOutput = serde_json::from_slice(json).context("invalid ffprobe JSON")?;
    let stream = probe
        .streams
        .into_iter()
        .next()
        .context("no video stream found")?;
    ensure!(
        stream.width > 0 && stream.height > 0,
        "invalid video dimensions: {}x{}",
        stream.width,
        stream.height
    );
    Ok(stream)
}

fn parse_frame_rate(rate: &str) -> Option<f64> {
    let (numerator, denominator) = rate.split_once('/')?;
    let numerator: u32 = numerator.parse().ok()?;
    let denominator: u32 = denominator.parse().ok()?;
    if numerator == 0 || denominator == 0 {
        return None;
    }
    Some(f64::from(numerator) / f64::from(denominator))
}

fn decode_video(input: &Path, path: &str, stream: &VideoStream) -> Result<Vec<Frame>> {
    let size = format!("{}x{}", stream.width, stream.height);
    let mut child = Command::new(resolve_binary("ffmpeg"))
        .args(["-v", "error", "-nostdin", "-xerror", "-noautorotate", "-i"])
        .arg(input)
        // Match the probed stream and keep its frame count and RGB byte layout fixed.
        .args([
            "-map",
            "0:v:0",
            "-fps_mode",
            "passthrough",
            "-s",
            &size,
            "-sws_flags",
            "bilinear",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| command_error("ffmpeg", error))?;
    let stdout = child.stdout.take().expect("ffmpeg stdout is piped");
    let mut stderr = child.stderr.take().expect("ffmpeg stderr is piped");
    // Drain both pipes concurrently. A full stderr pipe can block ffmpeg mid-frame.
    let diagnostics = thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        stderr.read_to_end(&mut bytes)?;
        Ok::<_, io::Error>(bytes)
    });
    let diagnostics = match diagnostics {
        Ok(diagnostics) => diagnostics,
        Err(error) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error).context("failed to start ffmpeg stderr reader");
        }
    };

    let frames = read_frames(BufReader::new(stdout), path, stream.width, stream.height);
    if frames.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    let stderr = diagnostics
        .join()
        .map_err(|_| anyhow::anyhow!("ffmpeg stderr reader panicked"))?
        .context("failed to read ffmpeg stderr")?;
    let status = status.context("failed to wait for ffmpeg")?;
    match (frames, check_status("ffmpeg", path, status, &stderr)) {
        (Err(read_error), Err(exit_error)) => Err(read_error.context(exit_error)),
        (frames, status) => {
            status?;
            frames
        }
    }
}

fn read_frames(
    mut stdout: impl BufRead,
    path: &str,
    width: u32,
    height: u32,
) -> Result<Vec<Frame>> {
    let frame_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(ColorSpace::Rgb.channels()))
        .filter(|&bytes| bytes > 0)
        .context("invalid RGB frame size")?;
    let mut frames = Vec::new();
    while !stdout
        .fill_buf()
        .context("failed to read ffmpeg stdout")?
        .is_empty()
    {
        let frame_index = frames.len();
        let mut data = Vec::new();
        data.try_reserve_exact(frame_bytes)
            .context("failed to allocate RGB frame")?;
        data.resize(frame_bytes, 0);
        if let Err(error) = stdout.read_exact(&mut data) {
            if error.kind() == io::ErrorKind::UnexpectedEof {
                bail!(
                    "truncated RGB frame {frame_index} from {path}: expected {frame_bytes} bytes"
                );
            }
            return Err(error)
                .with_context(|| format!("failed to read RGB frame {frame_index} from {path}"));
        }
        frames.push(Frame {
            data,
            width,
            height,
            colorspace: ColorSpace::Rgb,
            source: FrameSource::Video {
                path: path.to_owned(),
                frame_index,
            },
        });
    }
    Ok(frames)
}

fn resolve_binary(binary: &str) -> OsString {
    resolve_binary_with_path(
        binary,
        std::env::var_os("PATH").as_deref(),
        &["/opt/homebrew/bin", "/usr/local/bin"],
    )
}

fn resolve_binary_with_path(
    binary: &str,
    path_env: Option<&OsStr>,
    fallback_dirs: &[&str],
) -> OsString {
    if let Some(paths) = path_env {
        let dirs: Vec<PathBuf> = std::env::split_paths(paths).collect();
        for dir in &dirs {
            let candidate = dir.join(binary);
            if candidate.is_file() {
                return candidate.into_os_string();
            }
        }
        #[cfg(target_os = "macos")]
        if dirs.iter().any(|dir| dir == Path::new("/usr/bin")) {
            for dir in fallback_dirs {
                let candidate = Path::new(dir).join(binary);
                if candidate.is_file() {
                    return candidate.into_os_string();
                }
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = fallback_dirs;
    } else {
        let _ = fallback_dirs;
    }
    OsString::from(binary)
}

fn command_error(binary: &str, error: io::Error) -> anyhow::Error {
    let message = if error.kind() == io::ErrorKind::NotFound {
        format!("{binary} not found on PATH; install FFmpeg and add its binaries to PATH")
    } else {
        format!("failed to run {binary}")
    };
    anyhow::Error::new(error).context(message)
}

fn check_status(binary: &str, path: &str, status: ExitStatus, stderr: &[u8]) -> Result<()> {
    if !status.success() {
        let diagnostics = String::from_utf8_lossy(stderr);
        let diagnostics = diagnostics.trim();
        if diagnostics.is_empty() {
            bail!("{binary} failed for {path} ({status})");
        }
        bail!("{binary} failed for {path} ({status}): {diagnostics}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_json_parses_dimensions_and_frame_rates() {
        for (rate, expected) in [
            ("30000/1001", Some(30000.0 / 1001.0)),
            ("25/1", Some(25.0)),
            ("0/0", None),
        ] {
            let json =
                format!(r#"{{"streams":[{{"width":64,"height":48,"avg_frame_rate":"{rate}"}}]}}"#);
            let stream = parse_probe(json.as_bytes()).unwrap();
            assert_eq!((stream.width, stream.height), (64, 48));
            assert_eq!(
                stream.avg_frame_rate.as_deref().and_then(parse_frame_rate),
                expected
            );
        }
    }

    #[test]
    fn probe_json_rejects_missing_stream_and_zero_dimensions() {
        for json in [br#"{"streams":[]}"#.as_slice(), b"{}"] {
            assert_eq!(
                parse_probe(json).err().unwrap().to_string(),
                "no video stream found"
            );
        }
        for json in [
            br#"{"streams":[{"width":0,"height":48}]}"#.as_slice(),
            br#"{"streams":[{"width":64,"height":0}]}"#,
        ] {
            assert!(
                parse_probe(json)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("invalid video dimensions")
            );
        }
    }

    #[test]
    fn rgb_reader_slices_frames_at_exact_boundaries() {
        let bytes = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let frames = read_frames(
            BufReader::with_capacity(2, bytes.as_slice()),
            "test.mov",
            2,
            1,
        )
        .unwrap();
        assert_eq!(frames.len(), 2);
        for (frame_index, frame) in frames.iter().enumerate() {
            assert_eq!(frame.data, bytes[frame_index * 6..][..6]);
            assert_eq!((frame.width, frame.height), (2, 1));
            assert_eq!(frame.colorspace, ColorSpace::Rgb);
            assert!(
                matches!(&frame.source, FrameSource::Video { path, frame_index: index } if path == "test.mov" && *index == frame_index)
            );
        }
        assert!(
            read_frames(io::empty(), "test.mov", 2, 1)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rgb_reader_rejects_truncated_tail() {
        let bytes = [0; 7];
        let error = read_frames(bytes.as_slice(), "test.mov", 2, 1).unwrap_err();
        assert!(error.to_string().contains("truncated RGB frame 1"));
    }

    #[test]
    fn load_video_decodes_synthetic_clip() -> Result<()> {
        for binary in ["ffmpeg", "ffprobe"] {
            match Command::new(binary).arg("-version").output() {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    eprintln!("skipping video smoke test: {binary} is missing from PATH");
                    return Ok(());
                }
                result => {
                    let output = result?;
                    check_status(binary, "-version", output.status, &output.stderr)?;
                }
            }
        }

        let tmp = tempfile::TempDir::new()?;
        let path = tmp.path().join("synthetic clip.avi");
        let output = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=0.2:size=64x48:rate=10",
                "-c:v",
                "mpeg4",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&path)
            .output()?;
        let path = path.to_str().context("non-UTF-8 temp file path")?;
        check_status("ffmpeg", path, output.status, &output.stderr)?;

        let sequence = load_video(path)?;
        assert_eq!(sequence.fps, Some(10.0));
        assert_eq!(sequence.frames.len(), 2);
        for (frame_index, frame) in sequence.frames.iter().enumerate() {
            assert_eq!((frame.width, frame.height), (64, 48));
            assert_eq!(frame.colorspace, ColorSpace::Rgb);
            assert_eq!(frame.data.len(), 64 * 48 * 3);
            assert!(frame.data.iter().any(|&value| value != 0));
            assert!(
                matches!(&frame.source, FrameSource::Video { path: source, frame_index: index }
                if source == path && *index == frame_index)
            );
        }
        Ok(())
    }

    #[test]
    fn resolve_binary_respects_custom_path_and_macos_finder_fallback() -> Result<()> {
        let tmp = tempfile::TempDir::new()?;
        let path_dir = tmp.path().join("bin");
        let fallback_dir = tmp.path().join("homebrew");
        std::fs::create_dir_all(&path_dir)?;
        std::fs::create_dir_all(&fallback_dir)?;
        let path_tool = path_dir.join("ffmpeg");
        let fallback_tool = fallback_dir.join("ffmpeg");
        std::fs::write(&path_tool, b"")?;
        std::fs::write(&fallback_tool, b"")?;

        let custom = std::env::join_paths([&path_dir])?;
        assert_eq!(
            resolve_binary_with_path("ffmpeg", Some(&custom), &[fallback_dir.to_str().unwrap()]),
            path_tool.as_os_str()
        );

        let missing_custom = std::env::join_paths([tmp.path().join("empty")])?;
        assert_eq!(
            resolve_binary_with_path(
                "ffmpeg",
                Some(&missing_custom),
                &[fallback_dir.to_str().unwrap()]
            ),
            OsStr::new("ffmpeg")
        );

        #[cfg(target_os = "macos")]
        {
            let finder_path = OsStr::new("/usr/bin:/bin");
            assert_eq!(
                resolve_binary_with_path(
                    "ffmpeg",
                    Some(finder_path),
                    &[fallback_dir.to_str().unwrap()]
                ),
                fallback_tool.as_os_str()
            );
        }
        Ok(())
    }
}
