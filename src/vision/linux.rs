//! Linux screen capture through the XDG Screenshot portal.
//!
//! GNOME on Wayland gives an unprivileged app no global pointer position, so
//! Bolo cannot know what the user points at. Instead it asks: the portal's
//! interactive dialog lets the user select the area. Just before that, a
//! non-interactive capture of the whole display provides the context image
//! and, by finding the selected pixels in it, where to outline the region.
//! If that capture is refused, the selected area is still sent on its own.

use super::shot::{self, Budget, Shot};
#[cfg(target_os = "linux")]
use anyhow::anyhow;
use anyhow::Result;
use image::RgbImage;

/// Builds the shot from the user-selected `crop` and, when available, the
/// whole-display `frame` captured just before.
pub fn shot_from_selection(crop: &RgbImage, frame: Option<&RgbImage>, budget: Budget) -> Shot {
    let region = frame.and_then(|f| shot::locate(f, crop));
    if frame.is_some() && region.is_none() {
        eprintln!(
            "[vision] selected area not found in the display capture; context image has no outline"
        );
    }
    shot::render(crop, frame, region, budget)
}

/// The runtime every portal call runs on, for the life of the process.
///
/// ashpd keeps one D-Bus connection for the whole process, and that
/// connection's reader and executor tasks run on the runtime that was current
/// when it was first made. A runtime made for one capture and dropped after it
/// takes them down, and every later capture then waits for an answer to a
/// request that was never sent.
#[cfg(target_os = "linux")]
fn portal_runtime() -> Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    if let Some(runtime) = RUNTIME.get() {
        return Ok(runtime);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("bolo-portal")
        .enable_all()
        .build()?;
    Ok(RUNTIME.get_or_init(|| runtime))
}

/// Captures the area the user selects in the portal dialog. `on_captured`
/// runs as soon as the portal hands back the selected area.
#[allow(dead_code)]
pub fn capture_shot(budget: Budget, on_captured: &dyn Fn()) -> Result<Shot> {
    #[cfg(target_os = "linux")]
    {
        let fut = async {
            let frame = match portal_screenshot(false).await {
                Ok(frame) => Some(frame),
                Err(e) => {
                    eprintln!("[vision] full-display capture unavailable ({e:#}); sending the selected area alone");
                    None
                }
            };
            let crop = portal_screenshot(true).await?;
            Ok::<_, anyhow::Error>((frame, crop))
        };
        let runtime = portal_runtime()?;
        let (frame, crop) = match tokio::runtime::Handle::try_current() {
            Ok(_) => tokio::task::block_in_place(|| wait_for(runtime, fut))?,
            Err(_) => wait_for(runtime, fut)?,
        };
        on_captured();
        Ok(shot_from_selection(&crop, frame.as_ref(), budget))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (budget, on_captured);
        Err(anyhow::anyhow!(
            "Linux portal screenshot unavailable on non-Linux platform"
        ))
    }
}

/// Runs `fut` on `runtime` and waits for it here, whatever thread this is.
#[cfg(target_os = "linux")]
fn wait_for<T: Send + 'static>(
    runtime: &tokio::runtime::Runtime,
    fut: impl std::future::Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    runtime.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx.recv()
        .map_err(|_| anyhow!("the portal task ended without an answer"))?
}

/// One portal screenshot, decoded. The portal writes the image to a file
/// for this request; Bolo keeps only its own crop, so that file is removed.
#[cfg(target_os = "linux")]
async fn portal_screenshot(interactive: bool) -> Result<RgbImage> {
    use ashpd::desktop::screenshot::Screenshot;
    let response = Screenshot::request()
        .interactive(interactive)
        .modal(interactive)
        .send()
        .await?
        .response()?;
    let uri = url::Url::parse(response.uri().as_str())?;
    let path = uri
        .to_file_path()
        .map_err(|_| anyhow!("invalid screenshot URI path"))?;
    let decoded = image::open(&path).map(|img| img.to_rgb8());
    let _ = std::fs::remove_file(&path);
    Ok(decoded?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Rgb;

    fn frame() -> RgbImage {
        shot::test_frame(1920, 1080)
    }

    #[test]
    fn selection_found_in_the_frame_gets_an_outlined_context_image() {
        let frame = frame();
        let crop = kernels::crop(&frame, 600, 300, 500, 300);
        let shot = shot_from_selection(&crop, Some(&frame), Budget::STANDARD);
        assert_eq!(shot.crop.dimensions(), (506, 306));
        let ctx = shot.context.expect("context image");
        assert_eq!(ctx.width(), shot::CONTEXT_LONG_EDGE);
        let s = 768.0 / 1920.0;
        let left = (600.0 * s) as u32 - 1;
        assert_eq!(*ctx.get_pixel(left, (450.0 * s) as u32), shot::BORDER_COLOR);
        assert!((shot.region_fraction - (500.0 * 300.0) / (1920.0 * 1080.0)).abs() < 1e-9);
    }

    #[test]
    fn selection_without_a_frame_is_sent_alone() {
        let crop = kernels::crop(&frame(), 0, 0, 400, 200);
        let shot = shot_from_selection(&crop, None, Budget::STANDARD);
        assert!(shot.context.is_none());
        assert_eq!(shot.crop.dimensions(), (406, 206));
    }

    #[test]
    fn whole_screen_selection_is_fitted_to_the_budget() {
        let frame = RgbImage::from_fn(3840, 2160, |x, y| {
            Rgb([(x % 256) as u8, (y % 256) as u8, 7])
        });
        let shot = shot_from_selection(&frame, Some(&frame), Budget::STANDARD);
        let (w, h) = shot.crop.dimensions();
        assert!(Budget::STANDARD.fits(w, h), "{w}x{h}");
        assert_eq!(shot.region_fraction, 1.0);
    }
}
