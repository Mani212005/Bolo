pub mod freeze;
pub mod gesture;
#[cfg(any(target_os = "linux", test))]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod shot;
#[cfg(any(target_os = "macos", test))]
pub mod table;

pub use gesture::CircleGestureDetector;

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const DEFAULT_MAX_AGE_SECS: u64 = 7 * 24 * 3600; // 7 days
pub const DEFAULT_MAX_BYTES: u64 = 500 * 1024 * 1024; // 500 MB
pub const ACCIDENTAL_THRESHOLD_SECS: f64 = 2.5;

/// One finished capture: the framed crop, and the small full-screen context
/// image when the platform captured the whole display.
#[derive(Debug, Clone, PartialEq)]
pub struct Captured {
    pub image: PathBuf,
    pub context: Option<PathBuf>,
    /// Crop area over display area, in 0..=1.
    pub region_fraction: f64,
}

/// `context-2.png` -> `context-2-screen.png`, next to it.
pub fn context_image_path(crop: &Path) -> PathBuf {
    let stem = crop
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("context");
    crop.with_file_name(format!("{stem}-screen.png"))
}

/// Pays the screen grab's one-time start-up cost now, so the first screenshot
/// is as quick as the rest. A no-op where there is none.
pub fn prewarm() {
    #[cfg(target_os = "macos")]
    macos::prewarm();
}

/// One display as it was when Control went down ([`freeze`]).
pub struct FrozenFrame {
    #[cfg(target_os = "macos")]
    pub(crate) frame: macos::Frame,
}

#[cfg(all(test, target_os = "macos"))]
impl FrozenFrame {
    /// A stand-in for a grabbed display, for tests that need no screen.
    pub(crate) fn blank() -> Self {
        Self {
            frame: macos::Frame::blank(),
        }
    }
}

/// What keeps the platform from letting Bolo capture the screen, in words for
/// the user.
pub fn permission_problem() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    return macos::screen_recording_problem();
    #[cfg(not(target_os = "macos"))]
    None
}

/// Grabs the display under `pointer` now, for the captures made while
/// Control stays down. `None` where the platform has no such grab or the
/// grab failed.
pub fn freeze_screen(pointer: (f64, f64)) -> Option<FrozenFrame> {
    #[cfg(target_os = "macos")]
    {
        macos::grab_frame(pointer).map(|frame| FrozenFrame { frame })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pointer;
        None
    }
}

/// Captures what the user points at into `output_path` (a PNG), plus the
/// context image next to it.
///
/// `pointer` is the logical point the user pointed at (the circle's centre
/// on macOS, or `None` for the current pointer). Linux has no global
/// pointer read on Wayland, so it asks the user to select the area instead.
///
/// `frozen` is the screen grabbed when Control went down; when it shows the
/// display under `pointer`, the capture is cut from it instead of from the
/// screen as it is now.
///
/// `on_captured` runs once the image has actually been taken, before it is
/// processed or saved, and not at all when the capture fails.
pub fn capture_screen(
    pointer: Option<(f64, f64)>,
    frozen: Option<&FrozenFrame>,
    output_path: &Path,
    budget: shot::Budget,
    context_policy: shot::ContextPolicy,
    on_captured: &dyn Fn(),
) -> Result<Captured> {
    #[cfg(target_os = "macos")]
    {
        let frozen = frozen.map(|f| &f.frame);
        let shot = macos::capture_shot(pointer, frozen, budget, on_captured)?;
        save_shot(&shot, output_path, context_policy)
    }
    #[cfg(target_os = "linux")]
    {
        let _ = (pointer, frozen);
        let shot = linux::capture_shot(budget, on_captured)?;
        save_shot(&shot, output_path, context_policy)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (
            pointer,
            frozen,
            output_path,
            budget,
            context_policy,
            on_captured,
        );
        Err(anyhow::anyhow!(
            "Screen capture not supported on this operating system"
        ))
    }
}

/// Writes the shot's images: the crop to `output_path`, the context image to
/// [`context_image_path`].
pub fn save_shot(
    shot: &shot::Shot,
    output_path: &Path,
    context_policy: shot::ContextPolicy,
) -> Result<Captured> {
    shot::encode_png(&shot.crop, output_path)?;
    let context = match (&shot.context, context_policy) {
        (_, shot::ContextPolicy::Never) => None,
        (Some(img), _) => {
            let path = context_image_path(output_path);
            shot::encode_png(img, &path)?;
            Some(path)
        }
        (None, _) => None,
    };
    let (w, h) = shot.crop.dimensions();
    eprintln!(
        "[vision] crop {w}x{h} tokens={} region={:.0}% of display context={}",
        shot::Budget::tokens_for(w, h),
        shot.region_fraction * 100.0,
        context.as_ref().map_or("none".into(), |c| {
            let (cw, ch) = shot.context.as_ref().map_or((0, 0), |i| i.dimensions());
            format!("{cw}x{ch} {}", c.display())
        })
    );
    Ok(Captured {
        image: output_path.to_path_buf(),
        context,
        region_fraction: shot.region_fraction,
    })
}

/// The images to hand the agent, in order: each crop, followed by its
/// context image when `policy` wants it for this dictation. Only completed
/// captures are delivered.
pub fn delivered_images(
    crops: &[PathBuf],
    captures: &[Captured],
    policy: shot::ContextPolicy,
    transcript: &str,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for crop in crops {
        let done = captures.iter().find(|c| &c.image == crop);
        if let Some(captured) = done {
            out.push(crop.clone());
            if let Some(context) = &captured.context {
                if shot::wants_context(policy, captured.region_fraction, transcript) {
                    out.push(context.clone());
                }
            }
        }
    }
    out
}

/// Evaluates if a completed recording session should be discarded as an accidental tap.
pub fn is_accidental_session(has_transcript: bool, has_context: bool, duration_s: f64) -> bool {
    if has_transcript || has_context {
        false
    } else {
        duration_s < ACCIDENTAL_THRESHOLD_SECS
    }
}

/// Writes the structured Markdown context bundle (context.md) to disk.
pub fn write_context_bundle(
    session_dir: &Path,
    transcript: &str,
    images: &[PathBuf],
) -> Result<PathBuf> {
    std::fs::create_dir_all(session_dir)?;
    let trimmed = transcript.trim();
    let mut markdown = String::from("# Bolo session\n\n");

    if trimmed.is_empty() {
        markdown.push_str("_No transcript captured._\n");
    } else {
        markdown.push_str(trimmed);
        markdown.push('\n');
    }

    if !images.is_empty() {
        markdown.push_str("\n## Screen context\n\n");
        let mut crop_number = 0;
        for image_path in images {
            let filename = image_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("context.png");
            if filename.ends_with("-screen.png") {
                markdown.push_str(&format!(
                    "![Context {crop_number}: full screen, region outlined]({filename})\n\n"
                ));
            } else {
                crop_number += 1;
                markdown.push_str(&format!("![Context {crop_number}]({filename})\n\n"));
            }
        }
    }

    let markdown_path = session_dir.join("context.md");
    std::fs::write(&markdown_path, markdown)?;
    Ok(markdown_path)
}

#[derive(Debug, Clone)]
pub struct StoredSession {
    pub path: PathBuf,
    pub modified_at: SystemTime,
    pub bytes: u64,
}

/// Enforces the disk quota and 7-day age retention policy.
pub fn prune_sessions(sessions_dir: &Path, max_age_secs: u64, max_bytes: u64) -> Result<usize> {
    if !sessions_dir.exists() {
        return Ok(0);
    }

    let entries = std::fs::read_dir(sessions_dir)?;
    let mut sessions: Vec<StoredSession> = Vec::new();
    let now = SystemTime::now();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let metadata = entry.metadata()?;
        let modified_at = metadata.modified().unwrap_or(now);
        let bytes = calculate_dir_bytes(&path)?;
        sessions.push(StoredSession {
            path,
            modified_at,
            bytes,
        });
    }

    let max_age = Duration::from_secs(max_age_secs);
    let mut removed_count = 0;
    let mut kept: Vec<StoredSession> = Vec::new();

    for session in sessions {
        let age = now.duration_since(session.modified_at).unwrap_or_default();
        if age > max_age {
            if std::fs::remove_dir_all(&session.path).is_ok() {
                removed_count += 1;
            }
        } else {
            kept.push(session);
        }
    }

    // Sort kept sessions by modified_at ascending (oldest first)
    kept.sort_by_key(|s| s.modified_at);
    let mut total_bytes: u64 = kept.iter().map(|s| s.bytes).sum();

    for session in kept {
        if total_bytes <= max_bytes {
            break;
        }
        if std::fs::remove_dir_all(&session.path).is_ok() {
            total_bytes = total_bytes.saturating_sub(session.bytes);
            removed_count += 1;
        }
    }

    Ok(removed_count)
}

fn calculate_dir_bytes(dir: &Path) -> Result<u64> {
    let mut total = 0;
    for entry in std::fs::read_dir(dir)?.flatten() {
        let path = entry.path();
        if path.is_file() {
            total += entry.metadata()?.len();
        } else if path.is_dir() {
            total += calculate_dir_bytes(&path)?;
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_temp_dir(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("bolo_test_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let _ = std::fs::create_dir_all(&path);
        path
    }

    #[test]
    fn test_accidental_session_policy() {
        assert!(is_accidental_session(false, false, 1.5));
        assert!(is_accidental_session(false, false, 2.49));
        assert!(!is_accidental_session(false, false, 2.5));
        assert!(!is_accidental_session(true, false, 1.0));
        assert!(!is_accidental_session(false, true, 0.5));
        assert!(!is_accidental_session(true, true, 0.5));
    }

    #[test]
    fn test_write_context_bundle_creation() -> Result<()> {
        let temp_dir = make_test_temp_dir("write_bundle");
        let session_dir = temp_dir.join("session_1");

        let img1 = session_dir.join("context-1.png");
        let img2 = session_dir.join("context-2.png");
        let images = vec![img1, img2];

        let markdown_path = write_context_bundle(&session_dir, "Hello Bolo vision", &images)?;
        assert!(markdown_path.exists());

        let content = std::fs::read_to_string(markdown_path)?;
        assert!(content.contains("# Bolo session"));
        assert!(content.contains("Hello Bolo vision"));
        assert!(content.contains("![Context 1](context-1.png)"));
        assert!(content.contains("![Context 2](context-2.png)"));

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    /// Pins a session directory's age. Without it, sessions created back to back
    /// can share a modification time, and pruning order then follows `read_dir`.
    fn set_session_age(path: &Path, age_secs: u64) -> Result<()> {
        std::fs::File::open(path)?
            .set_modified(SystemTime::now() - Duration::from_secs(age_secs))?;
        Ok(())
    }

    #[test]
    fn test_prune_sessions_age_and_quota() -> Result<()> {
        let temp_dir = make_test_temp_dir("prune");
        let sessions_dir = temp_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir)?;

        // Session 1: Old session (> 7 days)
        let s1 = sessions_dir.join("s1");
        std::fs::create_dir(&s1)?;
        let big_file = s1.join("context-1.png");
        let data = vec![0u8; 100 * 1024]; // 100 KB
        std::fs::write(&big_file, &data)?;
        set_session_age(&s1, 8 * 86400)?;

        // Session 2: Recent small session
        let s2 = sessions_dir.join("s2");
        std::fs::create_dir(&s2)?;
        std::fs::write(s2.join("context.md"), "recent small")?;
        set_session_age(&s2, 60)?;

        // s1 is older than the 7-day limit, so the age check removes it before the 50 KB quota runs
        let removed = prune_sessions(&sessions_dir, 7 * 86400, 50 * 1024)?;
        assert_eq!(removed, 1);
        assert!(!s1.exists());
        assert!(s2.exists());

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_prune_sessions_quota_drops_the_oldest_session_first() -> Result<()> {
        let temp_dir = make_test_temp_dir("prune_quota");
        let sessions_dir = temp_dir.join("sessions");
        std::fs::create_dir_all(&sessions_dir)?;

        // Both are inside the 7-day window, so only the quota can remove one.
        let older = sessions_dir.join("older");
        std::fs::create_dir(&older)?;
        std::fs::write(older.join("context-1.png"), vec![0u8; 100 * 1024])?;
        set_session_age(&older, 2 * 3600)?;

        let newer = sessions_dir.join("newer");
        std::fs::create_dir(&newer)?;
        std::fs::write(newer.join("context.md"), "recent small")?;
        set_session_age(&newer, 3600)?;

        let removed = prune_sessions(&sessions_dir, 7 * 86400, 50 * 1024)?;
        assert_eq!(removed, 1);
        assert!(!older.exists());
        assert!(newer.exists());

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_context_image_path_sits_next_to_the_crop() {
        assert_eq!(
            context_image_path(Path::new("/s/session_1/context-2.png")),
            PathBuf::from("/s/session_1/context-2-screen.png")
        );
    }

    #[test]
    fn never_context_policy_does_not_save_the_context_image() {
        let temp_dir = make_test_temp_dir("never_context");
        let crop_path = temp_dir.join("context-1.png");
        let context_path = context_image_path(&crop_path);
        let shot = shot::Shot {
            crop: image::RgbImage::from_pixel(8, 8, image::Rgb([1, 2, 3])),
            context: Some(image::RgbImage::from_pixel(16, 16, image::Rgb([4, 5, 6]))),
            region_fraction: 0.25,
        };
        let captured = save_shot(&shot, &crop_path, shot::ContextPolicy::Never).unwrap();
        assert!(crop_path.exists());
        assert!(!context_path.exists());
        assert_eq!(captured.context, None);
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn auto_context_policy_saves_both_images_privately_in_a_new_session_folder() {
        use std::os::unix::fs::PermissionsExt;
        let temp_dir = make_test_temp_dir("auto_context");
        let session_dir = temp_dir.join("session_1");
        assert!(!session_dir.exists());
        let crop_path = session_dir.join("context-1.png");
        let shot = shot::Shot {
            crop: image::RgbImage::from_pixel(8, 6, image::Rgb([1, 2, 3])),
            context: Some(image::RgbImage::from_pixel(16, 12, image::Rgb([4, 5, 6]))),
            region_fraction: 0.25,
        };
        let captured = save_shot(&shot, &crop_path, shot::ContextPolicy::Auto).unwrap();
        let context_path = captured.context.expect("context image");
        assert_eq!(context_path, context_image_path(&crop_path));
        for (path, dims) in [(&crop_path, (8, 6)), (&context_path, (16, 12))] {
            assert_eq!(path.parent(), Some(session_dir.as_path()));
            assert_eq!(image::open(path).unwrap().to_rgb8().dimensions(), dims);
            let mode = std::fs::metadata(path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        }
        let _ = std::fs::remove_dir_all(temp_dir);
    }

    #[test]
    fn test_delivered_images_add_context_only_when_wanted() {
        use shot::ContextPolicy;
        let crop1 = PathBuf::from("/s/context-1.png");
        let crop2 = PathBuf::from("/s/context-2.png");
        let crop3 = PathBuf::from("/s/context-3.png");
        let captures = vec![
            Captured {
                image: crop1.clone(),
                context: Some(context_image_path(&crop1)),
                region_fraction: 0.2,
            },
            Captured {
                image: crop2.clone(),
                context: Some(context_image_path(&crop2)),
                region_fraction: 0.6,
            },
        ];
        // crop3 is still being captured: it is not delivered.
        let crops = vec![crop1.clone(), crop2.clone(), crop3.clone()];
        assert_eq!(
            delivered_images(&crops, &captures, ContextPolicy::Auto, "fix this"),
            vec![crop1.clone(), context_image_path(&crop1), crop2.clone()]
        );
        assert_eq!(
            delivered_images(
                &crops,
                &captures,
                ContextPolicy::Auto,
                "why is this page blank"
            ),
            vec![
                crop1.clone(),
                context_image_path(&crop1),
                crop2.clone(),
                context_image_path(&crop2)
            ]
        );
        assert_eq!(
            delivered_images(&crops, &captures, ContextPolicy::Never, "this page"),
            vec![crop1.clone(), crop2.clone()]
        );
    }

    #[test]
    fn test_bundle_labels_context_images() -> Result<()> {
        let temp_dir = make_test_temp_dir("bundle_labels");
        let images = vec![
            temp_dir.join("context-1.png"),
            temp_dir.join("context-1-screen.png"),
            temp_dir.join("context-2.png"),
        ];
        let md = std::fs::read_to_string(write_context_bundle(&temp_dir, "look", &images)?)?;
        assert!(md.contains("![Context 1](context-1.png)"));
        assert!(md.contains("![Context 1: full screen, region outlined](context-1-screen.png)"));
        assert!(md.contains("![Context 2](context-2.png)"));
        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }

    #[test]
    fn test_e2e_gesture_recognition_and_capture_flow() -> Result<()> {
        use image::{Rgb, RgbImage};
        use std::f64::consts::PI;

        let temp_dir = make_test_temp_dir("e2e_flow");
        let session_dir = temp_dir.join("session_99999");
        assert!(!session_dir.exists());

        // 1. Simulate gesture recognition during recording
        let mut detector = CircleGestureDetector::default();
        let mut detected_gesture = None;
        let center = (400.0, 300.0);

        for index in 0..48 {
            let angle = (index as f64) / 47.0 * 2.0 * PI;
            let point = (center.0 + 50.0 * angle.cos(), center.1 + 50.0 * angle.sin());
            let time = (index as f64) / 60.0;
            if let Some(g) = detector.add(point, time) {
                detected_gesture = Some(g);
            }
        }

        let gesture = detected_gesture.expect("Gesture detector should recognize the circle");

        // 2. Crop a fixture 2x display frame around the gesture, as macOS does,
        //    into a session directory that does not exist yet.
        let display = shot::Rect::new(0.0, 0.0, 1512.0, 982.0);
        let frame = RgbImage::from_fn(3024, 1964, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, ((x + y) % 256) as u8])
        });
        let region = shot::choose_region(display, gesture.center, &[]);
        let px = region.rect.to_pixels((0.0, 0.0), 2.0, frame.dimensions());
        let rendered = shot::render_region(&frame, px, shot::Budget::STANDARD);
        let img_path = session_dir.join("context-1.png");
        let captured = save_shot(&rendered, &img_path, shot::ContextPolicy::Auto)?;
        assert!(img_path.exists());
        assert_eq!(
            image::open(&img_path)?.to_rgb8().dimensions(),
            (1280 + 6, 800 + 6),
            "640x400 points at 2x, native, plus the 3 px frame"
        );
        let context = captured.context.clone().expect("context image");
        assert!(context.exists());
        assert!(captured.region_fraction < shot::CONTEXT_FRACTION);

        // 3. Verify accidental session policy keeps session with context even if duration is short and no speech
        let delivered = delivered_images(
            std::slice::from_ref(&img_path),
            std::slice::from_ref(&captured),
            shot::ContextPolicy::Auto,
            "",
        );
        assert_eq!(delivered, vec![img_path.clone(), context]);
        assert!(!is_accidental_session(false, !delivered.is_empty(), 1.0));

        // 4. Bundle markdown
        let md_path = write_context_bundle(&session_dir, "", &delivered)?;
        assert!(md_path.exists());
        let md_content = std::fs::read_to_string(md_path)?;
        assert!(md_content.contains("![Context 1](context-1.png)"));
        assert!(md_content.contains("(context-1-screen.png)"));

        let _ = std::fs::remove_dir_all(&temp_dir);
        Ok(())
    }
}
