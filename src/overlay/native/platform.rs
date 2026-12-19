use super::*;
#[cfg(any(test, target_os = "macos"))]
pub(in crate::overlay) fn appkit_event_instant(
    now: Instant,
    uptime_secs: f64,
    event_secs: f64,
) -> Instant {
    now.checked_sub(Duration::from_secs_f64((uptime_secs - event_secs).max(0.0)))
        .unwrap_or(now)
}

#[cfg(any(test, target_os = "macos"))]
pub(in crate::overlay) fn appkit_physical_click(source: Option<(i64, i64)>, marker: i64) -> bool {
    matches!(source, Some((0, user_data)) if user_data != marker)
}

#[cfg(target_os = "linux")]
fn visibility_hook(
    weak: std::sync::Weak<mpsc::Sender<Request>>,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
) -> crate::desktop::x11::HideHook {
    // The registry must not keep the worker alive. The fallback runs on the
    // capture thread and needs a synchronous acknowledgement of the X sync.
    Arc::new(move |hide| {
        let sender = weak.upgrade().ok_or_else(|| closed().to_string())?;
        let (done, ack) = mpsc::sync_channel(1);
        let command = if hide {
            Command::ForceHide
        } else {
            Command::ForceRestore
        };
        sender
            .send((
                command,
                Box::new(move |result| {
                    let _ = done.send(result);
                }),
            ))
            .map_err(|_| closed().to_string())?;
        if let Some(waker) = &waker {
            waker();
        }
        ack.recv()
            .map_err(|_| closed().to_string())?
            .map_err(|e| e.to_string())
    })
}

#[cfg(target_os = "macos")]
pub(in crate::overlay) use macos::Panels as Windows;
#[cfg(target_os = "windows")]
pub(in crate::overlay) use win32::Windows;
#[cfg(target_os = "linux")]
pub(in crate::overlay) use x11::Windows;

/// Create the platform HUD surfaces for one overlay. Only Windows can turn
/// capture exclusion off; the other backends ignore the setting.
pub(super) fn create(capture_exclusion: bool) -> ResultOf<Windows> {
    #[cfg(target_os = "windows")]
    {
        Windows::new(capture_exclusion)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = capture_exclusion;
        Windows::new()
    }
}

pub(super) fn install<S: Surfaces>(
    _windows: &mut S,
    _weak: std::sync::Weak<mpsc::Sender<Request>>,
    _waker: Option<Arc<dyn Fn() + Send + Sync>>,
) -> ResultOf<()> {
    #[cfg(target_os = "linux")]
    _windows.set_visibility_hook(visibility_hook(_weak, _waker))?;
    Ok(())
}
