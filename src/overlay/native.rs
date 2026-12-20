//! Single owner for native windows. Present/hide/restore acknowledgements are
//! sent only after the platform call completes, including server round trips.

use crate::{
    desktop::InputSource,
    i18n::{I18nCatalog, MsgKey},
};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};
use tiny_skia::Pixmap;
use tokio::sync::{broadcast, oneshot};

use super::{render::Renderer, *};

#[cfg(test)]
mod clock_tests;
#[cfg(test)]
mod tests;

mod animation;
use crate::telemetry::history::HistorySteps;
pub(super) use animation::Animation;
pub(super) use animation::Cues;
use animation::{Canvas, FRAME, FeedbackInbox, MotionTrail, VisualReplay};

const LAYOUT_SETTLE: Duration = Duration::from_millis(250);
const SPEECH_EXPANSION: Duration = Duration::from_millis(160);

pub(super) use super::{DrawUpdate, Surfaces};

mod platform;
pub(super) use platform::*;
mod chrome;
use super::panel::QuickPanel;
use crate::{
    config::{HudAnchor, HudStyle, SkinId},
    control::CommandOutcome,
    i18n::Locale,
    tray::TrayAvailability,
};
pub(super) use chrome::Chrome;

#[allow(dead_code)] // Each backend produces a subset of the portable input events.
pub(super) enum UiInput {
    Click(i32, i32, InputSource, Instant),
    RootClick {
        source: InputSource,
        local: (i32, i32),
        root: (i32, i32),
        time: u32,
        predates: bool,
    },
    // Global physical pointer coordinates, local panel coordinates.
    Press(i32, i32),
    Motion(i32, i32),
    Release(i32, i32),
    CancelDrag,
    Leave,
    PillClick(i32, i32),
    PanelClick(i32, i32),
    PanelHover(Option<(i32, i32)>),
    PanelDrag(i32, i32, bool),
    PanelScroll(i32),
    CardScroll(i32),
    TogglePanel,
    Text(String),
    Backspace,
    Enter,
    Escape,
    FocusLost,
    Redraw,
}

#[derive(Clone)]
pub(super) struct Events(broadcast::Sender<Result<OverlayEvent, String>>);

impl Default for Events {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}

impl Events {
    pub(super) fn send(&self, event: OverlayEvent) {
        let _ = self.0.send(Ok(event));
    }

    pub(super) fn stream(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        Box::pin(futures::stream::unfold(
            self.0.subscribe(),
            |mut rx| async move {
                let item = match rx.recv().await {
                    Ok(value) => value.map_err(OverlayError::Backend),
                    Err(broadcast::error::RecvError::Closed) => return None,
                    Err(error) => Err(OverlayError::Backend(error.to_string())),
                };
                Some((item, rx))
            },
        ))
    }
}

enum Command {
    Replay(HistorySteps),
    CancelReplay,
    ClearTrusted(u64),
    Present(Scene, Option<HudContext>),
    Reserved(PresentationTicket, Scene, HudContext),
    Finish(Scene, HudContext),
    Wake,
    SkinReady,
    TogglePanel,
    Locale(Locale),
    Skin(SkinId),
    Anchor(HudAnchor),
    Style(HudStyle),
    Tray(TrayAvailability),
    Panel(Box<QuickPanel>),
    Outcome(CommandOutcome),
    #[allow(dead_code)]
    ForceHide,
    #[allow(dead_code)]
    ForceRestore,
    Hide,
    Restore,
}

type Reply = Box<dyn FnOnce(ResultOf<()>) + Send>;
type Request = (Command, Reply);

#[derive(Clone, Default)]
struct Shared {
    actions: PanelEvents,
    wake_pending: Arc<std::sync::atomic::AtomicBool>,
    slot: PresentationSlot,
    trusted: Arc<Mutex<Option<TrustedPresentation>>>,
    minimum_generation: Arc<AtomicU64>,
    feedback: Arc<Mutex<FeedbackInbox>>,
    trail: Arc<Mutex<MotionTrail>>,
    diagnostics: Arc<Mutex<Option<(f32, CaptureStrategy)>>>,
}

pub struct NativeOverlay {
    requests: Option<Arc<mpsc::Sender<Request>>>,
    shared: Shared,
    events: Events,
    waker: Option<Arc<dyn Fn() + Send + Sync>>,
    supports_confirmation: bool,
    worker: Option<thread::JoinHandle<()>>,
}

fn closed() -> OverlayError {
    OverlayError::Unavailable("overlay thread".into())
}

impl NativeOverlay {
    pub fn new() -> ResultOf<Self> {
        Self::with_top_offset(DEFAULT_TOP_OFFSET)
    }

    pub fn with_top_offset(top_offset: u32) -> ResultOf<Self> {
        Self::with_options(HudOptions {
            top_offset,
            scale: None,
            ..Default::default()
        })
    }

    pub fn with_options(options: HudOptions) -> ResultOf<Self> {
        #[cfg(target_os = "windows")]
        let create = {
            let capture_exclusion = options.capture_exclusion;
            move || Windows::with_capture_exclusion(capture_exclusion)
        };
        #[cfg(not(target_os = "windows"))]
        let create = Windows::new;
        Self::start(create, options)
    }

    #[cfg(all(target_os = "linux", feature = "wayland"))]
    pub(super) fn with_wayland_options(options: HudOptions) -> ResultOf<Self> {
        Self::start(wayland::Windows::new, options)
    }

    fn trigger_waker(&self) {
        if let Some(waker) = &self.waker {
            waker();
        }
    }

    fn wake(&self) {
        if !self.shared.wake_pending.swap(true, Ordering::AcqRel) {
            self.notify(Command::Wake);
        }
    }

    fn notify(&self, command: Command) {
        if let Some(tx) = &self.requests {
            let _ = tx.send((command, Box::new(|_| {})));
            self.trigger_waker();
        }
    }

    fn start<S: Surfaces + 'static>(
        create: impl FnOnce() -> ResultOf<S> + Send + 'static,
        options: HudOptions,
    ) -> ResultOf<Self> {
        type Startup = (Option<Arc<dyn Fn() + Send + Sync>>, bool);
        let (ready, started) = mpsc::sync_channel::<ResultOf<Startup>>(1);
        let (tx, rx) = mpsc::channel::<Request>();
        let tx = Arc::new(tx);
        let weak = Arc::downgrade(&tx);
        let shared = Shared::default();
        let worker_state = shared.clone();
        let events = Events::default();
        let sink = events.clone();
        let worker = thread::Builder::new()
            .name("deskdive-overlay".into())
            .spawn(move || {
                let windows = match create() {
                    Ok(w) => w,
                    Err(e) => {
                        let _ = ready.send(Err(e));
                        return;
                    }
                };
                let waker = windows.waker();
                let supports_confirmation = windows.supports_confirmation();
                let wake_pending = worker_state.wake_pending.clone();
                let mut hud = Hud::with_options(windows, sink.clone(), options, worker_state);
                if let Err(e) = platform::install(&mut hud.windows, weak.clone(), waker.clone()) {
                    let _ = ready.send(Err(e));
                    return;
                }
                let wake_tx = weak.clone();
                let wake_os = waker.clone();
                hud.windows.set_wake(Arc::new(move || {
                    if !wake_pending.swap(true, Ordering::AcqRel)
                        && let Some(tx) = wake_tx.upgrade()
                    {
                        let _ = tx.send((Command::Wake, Box::new(|_| {})));
                        if let Some(w) = &wake_os {
                            w();
                        }
                    }
                }));
                hud.chrome
                    .start_loader(weak, hud.options.skin.clone(), waker.clone());
                if ready
                    .send(Ok((waker.clone(), supports_confirmation)))
                    .is_err()
                {
                    return;
                }
                let has_waker = waker.is_some();
                let mut waiting = Vec::<Reply>::new();
                loop {
                    let request = match rx.try_recv() {
                        Ok(req) => Ok(req),
                        Err(mpsc::TryRecvError::Disconnected) => {
                            Err(mpsc::RecvTimeoutError::Disconnected)
                        }
                        Err(mpsc::TryRecvError::Empty) => {
                            if has_waker {
                                if let Err(e) = hud.windows.wait(hud.wait_duration(Instant::now()))
                                {
                                    let _ = sink.0.send(Err(e.to_string()));
                                    break;
                                }
                                match rx.try_recv() {
                                    Ok(req) => Ok(req),
                                    Err(mpsc::TryRecvError::Empty) => {
                                        Err(mpsc::RecvTimeoutError::Timeout)
                                    }
                                    Err(mpsc::TryRecvError::Disconnected) => {
                                        Err(mpsc::RecvTimeoutError::Disconnected)
                                    }
                                }
                            } else {
                                match hud.wait_duration(Instant::now()) {
                                    Some(timeout) => rx.recv_timeout(timeout),
                                    None => {
                                        rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                                    }
                                }
                            }
                        }
                    };
                    if matches!(&request, Ok((Command::Wake, _))) {
                        hud.shared.wake_pending.store(false, Ordering::Release);
                    }
                    if matches!(request, Err(mpsc::RecvTimeoutError::Disconnected)) {
                        break;
                    }
                    // Resolve pending clicks against the scene the person saw,
                    // before swapping review IDs or hiding the surfaces.
                    if let Err(e) = hud.poll() {
                        let _ = sink.0.send(Err(e.to_string()));
                        break;
                    }
                    if let Ok((command, done)) = request {
                        // Standalone callers use present() as a readiness barrier.
                        // Keep polling Stop while replacement controls settle.
                        let standalone = matches!(&command, Command::Present(_, None));
                        let result = hud.request(command);
                        if standalone
                            && result.is_ok()
                            && hud.mapped
                            && !hud.layout_settled(Instant::now())
                        {
                            waiting.push(done);
                        } else {
                            done(result);
                        }
                    }
                    if !waiting.is_empty() && hud.layout_settled(Instant::now()) {
                        for done in waiting.drain(..) {
                            done(Ok(()));
                        }
                    }
                }
                let _ = hud.windows.set_editing(false);
            })
            .map_err(|e| OverlayError::Unavailable(e.to_string()))?;
        let (waker, supports_confirmation) = started.recv().map_err(|_| closed())??;
        Ok(Self {
            requests: Some(tx),
            shared,
            events,
            waker,
            supports_confirmation,
            worker: Some(worker),
        })
    }

    fn request(&self, command: Command) -> BoxFuture<'_, ResultOf<()>> {
        Box::pin(async move {
            let (done, ack) = oneshot::channel();
            self.requests
                .as_ref()
                .ok_or_else(closed)?
                .send((
                    command,
                    Box::new(move |result| {
                        let _ = done.send(result);
                    }),
                ))
                .map_err(|_| closed())?;
            self.trigger_waker();
            ack.await.map_err(|_| closed())?
        })
    }
}

impl Drop for NativeOverlay {
    fn drop(&mut self) {
        self.requests.take();
        self.trigger_waker();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Overlay for NativeOverlay {
    fn set_locale(&self, v: Locale) {
        self.notify(Command::Locale(v))
    }
    fn set_skin(&self, v: SkinId) {
        self.notify(Command::Skin(v))
    }
    fn set_hud_anchor(&self, v: HudAnchor) {
        self.notify(Command::Anchor(v))
    }
    fn set_hud_style(&self, v: HudStyle) {
        self.notify(Command::Style(v))
    }
    fn set_tray_availability(&self, v: TrayAvailability) {
        self.notify(Command::Tray(v))
    }
    fn set_quick_panel(&self, v: QuickPanel) {
        self.notify(Command::Panel(Box::new(v)))
    }
    fn set_companion_outcome(&self, v: CommandOutcome) {
        self.notify(Command::Outcome(v))
    }
    fn panel_actions(&self) -> BoxStream<'static, PanelAction> {
        self.shared.actions.stream()
    }
    fn presentation_slot(&self) -> &PresentationSlot {
        &self.shared.slot
    }

    fn active_trusted(&self) -> Option<TrustedPresentation> {
        self.shared.trusted.lock().unwrap().clone()
    }

    fn clear_trusted(&self, presentation_id: u64) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::ClearTrusted(presentation_id))
    }

    fn supports_confirmation(&self) -> bool {
        self.supports_confirmation
    }

    fn is_visible_surface(&self) -> bool {
        true
    }

    fn toggle_quick_panel(&self) {
        self.notify(Command::TogglePanel);
    }

    fn present(&self, scene: Scene) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Present(scene, None))
    }

    fn present_reserved(
        &self,
        scene: Scene,
        context: HudContext,
        ticket: PresentationTicket,
    ) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Reserved(ticket, scene, context))
    }

    fn present_hud(&self, scene: Scene, context: HudContext) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Present(scene, Some(context)))
    }
    fn finish_hud(&self, scene: Scene, context: HudContext) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Finish(scene, context))
    }
    fn invalidate_feedback(&self, generation_id: u64) {
        // Do not wait for a busy inbox or the native presentation thread.
        self.shared
            .minimum_generation
            .fetch_max(generation_id.saturating_add(1), Ordering::Release);
        self.wake();
    }
    fn feedback(&self, cue: HudCue) {
        if cue.generation_id < self.shared.minimum_generation.load(Ordering::Acquire) {
            return;
        }
        if let HudCueKind::Pointer { at } = cue.kind {
            let Ok(mut trail) = self.shared.trail.try_lock() else {
                return;
            };
            trail.push(&cue, at);
            if !trail.has_samples() {
                return;
            }
        } else if matches!(&cue.kind, HudCueKind::Partial(text) if text.trim().is_empty()) {
            // A retraction has no later sample to repair a missed update. Keep
            // it ordered by the same generation and sequence as the transcript.
            self.shared.feedback.lock().unwrap().push(cue);
        } else if let Ok(mut inbox) = self.shared.feedback.try_lock() {
            inbox.push(cue);
        } else {
            return;
        }
        self.wake();
    }
    fn set_motion_trail(&self, enabled: bool) {
        self.shared.trail.lock().unwrap().enable(enabled);
        self.wake();
    }
    fn start_visual_replay(&self, steps: HistorySteps) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Replay(steps))
    }
    fn cancel_visual_replay(&self) {
        if let Some(tx) = &self.requests {
            let _ = tx.send((Command::CancelReplay, Box::new(|_| {})));
            self.trigger_waker();
        }
    }
    fn hud_diagnostics(&self) -> Option<(f32, CaptureStrategy)> {
        *self.shared.diagnostics.lock().unwrap()
    }
    fn events(&self) -> BoxStream<'static, ResultOf<OverlayEvent>> {
        self.events.stream()
    }
    fn hide_for_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Hide)
    }
    fn restore_after_capture(&self) -> BoxFuture<'_, ResultOf<()>> {
        self.request(Command::Restore)
    }
}

struct PriorStop {
    local: Rect,
    screen: Rect,
    expires: Instant,
    presented_at: Option<u32>,
    replaced_at: Option<u32>,
    drained: bool,
}

struct Hud<S> {
    chrome: Chrome,
    windows: S,
    events: Events,
    renderer: Renderer,
    scene: Option<Scene>,
    workspace: Rect,
    dock_id: String,
    layout: Option<PillLayout>,
    hidden: usize,
    mapped: bool,
    pending_remap: bool,
    displayed: Option<layout::InteractiveLayout>,
    prior_stops: Vec<PriorStop>,
    confirm_armed_at: Option<Instant>,
    pill_presented_time: Option<u32>,
    pill_presented_instant: Option<Instant>,
    confirm_presented_time: Option<u32>,
    desired_editing: bool,
    focused_editing: bool,
    // Local draft only. The accepted command lives in context.
    command: String,
    shared: Shared,
    context: HudContext,
    animation: Animation,
    expanding_since: Option<Instant>,
    replay: Option<VisualReplay>,
    fading: bool,
    canvas: Option<Canvas>,
    canvas_presentation: HudPresentation,
    replay_visible: bool,
    pill: Option<Pixmap>,
    next_frame: Instant,
    transient: bool,
    live: bool,
    retired: bool,
    deferred: bool,
    captures: Vec<bool>,
    countdown: Option<String>,
    expired_presentation: Option<u64>,
    last_panel_gen: Option<u64>,
    options: HudOptions,
}

impl<S: Surfaces> Hud<S> {
    #[cfg(test)]
    fn new(windows: S, events: Events) -> Self {
        Self::with_top_offset(windows, events, DEFAULT_TOP_OFFSET)
    }

    #[cfg(test)]
    fn with_top_offset(windows: S, events: Events, top_offset: u32) -> Self {
        Self::with_options(
            windows,
            events,
            HudOptions {
                top_offset,
                style: HudStyle::Pill,
                scale: None,
                ..Default::default()
            },
            Shared::default(),
        )
    }

    fn with_options(windows: S, events: Events, options: HudOptions, shared: Shared) -> Self {
        Self {
            chrome: Chrome::default(),
            windows,
            events,
            renderer: Renderer::new(),
            scene: None,
            workspace: Rect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            },
            dock_id: String::new(),
            layout: None,
            hidden: 0,
            mapped: false,
            pending_remap: false,
            displayed: None,
            prior_stops: Vec::new(),
            confirm_armed_at: None,
            pill_presented_time: None,
            pill_presented_instant: None,
            confirm_presented_time: None,
            desired_editing: false,
            focused_editing: false,
            command: String::new(),
            countdown: None,
            expired_presentation: None,
            last_panel_gen: Some(0),
            options,
            shared,
            context: HudContext::default(),
            animation: Animation::default(),
            expanding_since: None,
            replay: None,
            fading: false,
            canvas: None,
            canvas_presentation: HudPresentation::None,
            replay_visible: false,
            pill: None,
            next_frame: Instant::now(),
            transient: false,
            live: false,
            retired: false,
            deferred: false,
            captures: vec![],
        }
    }

    fn present_context(&mut self, scene: Scene, context: Option<HudContext>) -> ResultOf<()> {
        let live = context.is_some();
        let context = context.unwrap_or_default();
        if matches!(context.presentation, HudPresentation::Trusted(_))
            && !self.windows.supports_confirmation()
        {
            return Err(OverlayError::Unavailable(
                I18nCatalog::new(self.options.locale)
                    .text(MsgKey::CheckUnavailable)
                    .into(),
            ));
        }
        let reset = !live || !self.live || self.context.generation_id != context.generation_id;
        self.live = live;
        self.retired = false;
        self.accept_pending(context.generation_id);
        if reset || self.scene.as_ref().is_none_or(|old| old.pill != scene.pill) {
            self.animation = Animation::default();
            if matches!(scene.pill, PillState::Running | PillState::Listening) {
                self.chrome.motion.done = None;
            }
            let running = live && scene.pill == PillState::Running;
            self.shared
                .trail
                .lock()
                .unwrap()
                .reset(running.then_some(context.generation_id));
        }
        let exclusive = !matches!(context.presentation, HudPresentation::None);
        if exclusive {
            self.animation.partial.clear();
        }
        if exclusive
            || !matches!(
                scene.pill,
                PillState::Ready | PillState::Listening | PillState::Paused
            )
        {
            self.replay = None;
        }
        self.context = context;
        if let Err(error) = self.present(scene, true) {
            if exclusive {
                // Discard the retained frame before releasing the ticket. A
                // partial map or a failed layout acknowledgement may already
                // have exposed pixels, even though the request failed.
                self.scene = None;
                self.context = HudContext::default();
                self.layout = None;
                self.displayed = None;
                self.deferred = false;
                self.desired_editing = false;
                self.set_mapped(false)?;
            }
            return Err(error);
        }
        *self.shared.trusted.lock().unwrap() = match &self.context.presentation {
            HudPresentation::Trusted(card) => Some(card.clone()),
            _ => None,
        };
        Ok(())
    }

    fn request(&mut self, command: Command) -> ResultOf<()> {
        match command {
            Command::Wake => Ok(()),
            Command::SkinReady => {
                if self.chrome.loaded() {
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::TogglePanel => {
                if self.scene.is_none() {
                    self.present_ready()?;
                }
                let can_open = self
                    .scene
                    .as_ref()
                    .is_some_and(|s| Chrome::allows_panel(&s.pill, &self.context.presentation));
                if can_open {
                    self.chrome.toggle(&self.options.skin);
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::Locale(v) => {
                if self.options.locale == v {
                    return Ok(());
                }
                self.options.locale = v;
                self.relayout()
            }
            Command::Skin(v) => {
                self.options.skin = v.clone();
                self.chrome.select(v);
                self.redraw_chrome()
            }
            Command::Style(v) => {
                self.chrome.remember_style(self.options.style);
                self.options.style = v;
                self.relayout()
            }
            Command::Anchor(v) => {
                self.options.anchor = v;
                self.relayout()
            }
            Command::Tray(v) => {
                if self.chrome.tray == v {
                    return Ok(());
                }
                self.chrome.tray = v;
                self.relayout()
            }
            Command::Panel(v) => {
                let mute_changed = self.chrome.model.settings.muted != v.settings.muted;
                if self.chrome.model == *v {
                    return Ok(());
                }
                let rec_changed = self.chrome.model.recording != v.recording;
                let rec_active_changed =
                    self.chrome.model.recording.is_active() != v.recording.is_active();
                if mute_changed {
                    self.accept_pending(self.context.generation_id);
                    self.animation.partial.clear();
                }
                self.chrome.model = *v;
                self.chrome.invalidate();
                if rec_active_changed {
                    // present() already paints and acknowledges this layout in one frame.
                    return self.relayout();
                }
                if rec_changed && let Some(layout) = &mut self.layout {
                    layout.update_recording(&self.chrome.model.recording);
                }
                if self.chrome.open || mute_changed || rec_changed {
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::Outcome(v) => {
                self.chrome.motion.done = v.is_success().then(Instant::now);
                if self.chrome.compact {
                    self.redraw_chrome()?;
                }
                Ok(())
            }
            Command::Replay(steps) => {
                if !self.windows.supports_transient_canvas()
                    || self.context.presentation != HudPresentation::None
                    || self.scene.as_ref().is_some_and(|s| {
                        !matches!(
                            s.pill,
                            PillState::Ready | PillState::Listening | PillState::Paused
                        )
                    })
                {
                    return Err(OverlayError::Unavailable(
                        I18nCatalog::new(self.options.locale)
                            .text(if self.windows.supports_transient_canvas() {
                                MsgKey::PanelReplayBusy
                            } else {
                                MsgKey::ActivityReplayUnavailable
                            })
                            .into(),
                    ));
                }
                if self.scene.is_none() {
                    self.live = true;
                    self.present(
                        Scene {
                            revision: 0,
                            bounds: self.windows.workspace()?,
                            shapes: vec![],
                            pill: PillState::Ready,
                        },
                        true,
                    )?;
                }
                let replay = VisualReplay::new(
                    steps,
                    &self.renderer.displays,
                    self.workspace,
                    Instant::now(),
                )
                .ok_or_else(|| {
                    OverlayError::Unavailable(
                        I18nCatalog::new(self.options.locale)
                            .text(MsgKey::ActivityReplayUnavailable)
                            .into(),
                    )
                })?;
                self.replay = Some(replay);
                self.redraw_replay()
            }
            Command::CancelReplay => {
                if self.replay.take().is_some() {
                    self.redraw_replay()?;
                }
                Ok(())
            }
            Command::ClearTrusted(id) => {
                if let HudPresentation::Trusted(card) = &self.context.presentation
                    && card.presentation_id() == id
                {
                    let was_agent = matches!(card, TrustedPresentation::AgentPermission { .. });
                    self.context.presentation = HudPresentation::None;
                    *self.shared.trusted.lock().unwrap() = None;
                    self.shared.slot.dismiss(None);
                    if let Some(mut scene) = self.scene.clone() {
                        if matches!(scene.pill, PillState::Reviewing(_)) || was_agent {
                            scene.pill = PillState::Ready;
                        }
                        self.present(scene, true)?;
                    }
                }
                Ok(())
            }
            Command::Reserved(ticket, scene, context) => {
                let slot = self.shared.slot.clone();
                slot.commit(ticket, || self.present_context(scene, Some(context)))
            }
            Command::Present(scene, context) => {
                self.present_context(scene, context)?;
                self.shared.slot.dismiss(None);
                Ok(())
            }
            Command::Finish(scene, context) => {
                self.retired = false;
                self.replay = None;
                self.accept_pending(self.context.generation_id);
                self.animation.finish_turn();
                self.shared
                    .feedback
                    .lock()
                    .unwrap()
                    .drain(context.generation_id);
                self.context = context;
                self.present(scene, true)?;
                *self.shared.trusted.lock().unwrap() = None;
                self.shared.slot.dismiss(None);
                Ok(())
            }
            Command::Hide => {
                let strategy = self.windows.capture_strategy()?;
                self.record_strategy(strategy);
                let hide = strategy == CaptureStrategy::Hide;
                self.captures.push(hide);
                if hide {
                    self.hide()?;
                }
                Ok(())
            }
            Command::Restore => {
                if self
                    .captures
                    .pop()
                    .unwrap_or(self.deferred || self.pending_remap || self.hidden > 0)
                {
                    self.restore()?;
                }
                Ok(())
            }
            Command::ForceHide => {
                self.record_strategy(CaptureStrategy::Hide);
                self.hide()
            }
            Command::ForceRestore => self.restore(),
        }
    }

    fn redraw_replay(&mut self) -> ResultOf<()> {
        if self.hidden > 0 {
            self.deferred = true;
            return Ok(());
        }
        self.paint(Instant::now(), false, false)
    }

    fn record_strategy(&self, strategy: CaptureStrategy) {
        if let Some(layout) = &self.layout {
            *self.shared.diagnostics.lock().unwrap() = Some((layout.scale, strategy));
        }
    }

    fn set_mapped(&mut self, visible: bool) -> ResultOf<()> {
        if self.mapped != visible || self.pending_remap {
            // Either transition can leave just one surface visible.
            self.mapped = false;
            self.pending_remap = true;
            self.windows.set_visible(visible)?;
            self.mapped = visible;
            self.pending_remap = false;
        }
        Ok(())
    }

    fn set_focus(&mut self, editing: bool) -> ResultOf<()> {
        if self.focused_editing != editing {
            self.windows.set_editing(editing)?;
            self.focused_editing = editing;
        }
        Ok(())
    }

    fn hide(&mut self) -> ResultOf<()> {
        if self.hidden == 0 && (self.mapped || self.pending_remap) {
            self.set_focus(false)?;
            self.set_mapped(false)?;
        }
        self.hidden += 1;
        Ok(())
    }

    fn layout_settled(&self, now: Instant) -> bool {
        self.confirm_ready(now) && self.prior_stops.iter().all(|p| now >= p.expires)
    }

    fn confirm_ready(&self, now: Instant) -> bool {
        self.confirm_armed_at.is_none_or(|until| now >= until)
    }

    /// Commit only what the user can see. Hidden or failed frames cannot
    /// move the input barrier or grant keyboard focus.
    fn acknowledge_layout(&mut self) -> ResultOf<()> {
        if self.hidden != 0 || !self.mapped || self.pending_remap || self.deferred {
            return Ok(());
        }
        let next = self
            .layout
            .as_ref()
            .unwrap()
            .interactive(&self.scene.as_ref().unwrap().pill);
        if self.displayed != Some(next) {
            let old_presented_at = self.pill_presented_time;
            self.pill_presented_time = self.windows.presentation_time()?;
            let now = Instant::now();
            self.pill_presented_instant = Some(now);
            let until = now + LAYOUT_SETTLE;
            if let Some((local, screen)) = self.displayed.and_then(|old| old.stop) {
                if self.prior_stops.len() == 8 {
                    self.prior_stops.remove(0);
                }
                self.prior_stops.push(PriorStop {
                    local,
                    screen,
                    // A growing Pill changes local coordinates only. Fresh
                    // presses on its body must not hit an old local Stop.
                    expires: if next.stop.is_some_and(|(_, target)| target == screen) {
                        now
                    } else {
                        until
                    },
                    presented_at: old_presented_at,
                    replaced_at: self.pill_presented_time,
                    drained: false,
                });
            }
            if next.confirm.is_none() && next.permission_id.is_none() {
                self.confirm_armed_at = None;
                self.confirm_presented_time = None;
            } else if self.displayed.is_none_or(|old| {
                old.confirm != next.confirm
                    || old.review != next.review
                    || next.permission_id.is_some()
            }) {
                self.confirm_armed_at = Some(until);
                self.confirm_presented_time = self.pill_presented_time;
            }
            self.displayed = Some(next);
        }
        self.set_focus(self.desired_editing)
    }

    fn restore(&mut self) -> ResultOf<()> {
        self.hidden = self.hidden.saturating_sub(1);
        if self.hidden != 0 || self.scene.is_none() {
            return Ok(());
        }
        // Expire transient marks against the current clock while still
        // unmapped. Canvas::update repairs only the affected regions.
        let now = Instant::now();
        let full = self.deferred;
        let retired = self.retire_cues();
        let changed = self.live && !self.retired && self.accept_pending(self.context.generation_id);
        self.pending_remap |= !self.mapped;
        let due = self.chrome.motion.next.is_some_and(|at| now >= at);
        if full
            || changed
            || self.animation.active()
            || self.replay.is_some()
            || self.fading
            || retired
            || due
        {
            self.deferred = true;
            self.paint(now, full || changed || retired || due, full)?;
        }
        self.deferred = false;
        self.set_mapped(true)?;
        self.acknowledge_layout()
    }

    fn accept_pending(&mut self, generation: u64) -> bool {
        let pending = self.shared.feedback.lock().unwrap().drain(generation);
        let Some(scene) = &self.scene else {
            return false;
        };
        let mut repaint = false;
        for mut cue in pending {
            repaint |= match &mut cue.kind {
                HudCueKind::Partial(text) => {
                    if scene.pill != PillState::Listening
                        || self.chrome.model.settings.muted
                        || self.context.presentation != HudPresentation::None
                    {
                        continue;
                    }
                    if text.contains(char::is_control) || text.trim() != text {
                        *text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                    }
                    if *text == self.animation.partial {
                        continue;
                    }
                    if self.animation.partial.is_empty() && !self.chrome.compact {
                        let now = Instant::now();
                        self.expanding_since = Some(now);
                        self.next_frame = now + FRAME;
                    }
                    true
                }
                HudCueKind::Phase(_) | HudCueKind::ActionFinished => true,
                _ => false,
            };
            self.animation.accept(
                &scene.pill,
                cue,
                self.windows.supports_partial_canvas_updates(),
            );
        }
        repaint
    }

    fn layout(&mut self, scene: &Scene) -> ResultOf<PillLayout> {
        let mut displays = self.windows.displays()?;
        for m in &mut displays {
            m.scale_factor = match self.options.scale {
                Some(s) if s.is_finite() => s as f64,
                _ => self.windows.ui_scale(m)? as f64,
            };
        }
        displays
            .sort_by(|a, b| (a.bounds.x, a.bounds.y, &a.id).cmp(&(b.bounds.x, b.bounds.y, &b.id)));
        if displays != self.renderer.displays {
            self.replay = None;
            self.canvas = None;
        }
        let chosen = self
            .options
            .monitor_id
            .as_deref()
            .and_then(|id| displays.iter().find(|d| d.id == id))
            .or_else(|| displays.iter().find(|d| d.primary))
            .or_else(|| displays.first())
            .cloned()
            .unwrap_or(crate::desktop::MonitorInfo {
                id: String::new(),
                bounds: self.workspace,
                scale_factor: 1.0,
                primary: true,
                work_area: None,
            });
        self.dock_id = chosen.id.clone();
        let dock = chosen
            .work_area
            .and_then(|work| layout::intersection(chosen.bounds, work))
            .unwrap_or(chosen.bounds);
        let mut options = self.options.clone();
        options.scale = Some(chosen.scale_factor as f32);
        self.renderer.displays = displays;
        Ok(PillLayout::layout(
            scene,
            dock,
            options,
            &self.context.presentation,
            &mut self.renderer.fonts,
            self.windows.supports_confirmation(),
        ))
    }

    fn present(&mut self, scene: Scene, authoritative: bool) -> ResultOf<()> {
        let workspace = self.windows.workspace()?;
        let mut layout = self.layout(&scene)?;
        self.chrome.configure(
            &scene.pill,
            &self.context.presentation,
            self.live,
            &self.options,
            &mut layout,
        );
        if self.canvas_presentation == self.context.presentation
            && let Some(previous) = self.layout.as_ref().and_then(|l| l.card.as_ref())
            && let Some(card) = &mut layout.card
        {
            card.scroll = previous.scroll.min(card.overflow);
        }
        let transient = self.windows.supports_transient_canvas();

        let full = self.canvas.is_none()
            || workspace != self.workspace
            || self.canvas_presentation != self.context.presentation
            || self
                .layout
                .as_ref()
                .is_none_or(|old| old.scale != layout.scale || old.locale != layout.locale)
            || transient != self.transient
            || self.scene.as_ref().is_none_or(|old| {
                (!scene.shapes.is_empty() && old.bounds != scene.bounds)
                    || matches!(old.pill, PillState::Reviewing(_))
                        != matches!(scene.pill, PillState::Reviewing(_))
                    || old.shapes != scene.shapes
            });
        if full {
            self.replay_visible = false;
            self.canvas = Some(Canvas::new(self.renderer.annotations(
                &scene,
                workspace,
                &self.context.presentation,
                layout.scale,
            )?));
            self.canvas_presentation = self.context.presentation.clone();
        }
        if authoritative {
            self.desired_editing = scene.pill == PillState::Editing;
            if !self.desired_editing {
                self.command.clear();
            }
        }
        let now = Instant::now();
        self.countdown = scene.pill.countdown(now);
        self.transient = transient;
        self.workspace = workspace;
        self.layout = Some(layout);
        self.scene = Some(scene);
        self.next_frame = now + FRAME;
        let upload_canvas = full || self.deferred || self.windows.take_canvas_reset();
        // The retained pixels may already differ from the server's copy.
        // Clear this flag only once the entire presentation has succeeded.
        self.deferred = true;
        if self.hidden == 0 {
            self.pending_remap |= !self.mapped;
            self.paint(now, true, upload_canvas)?;
            self.deferred = false;
            self.set_mapped(true)?;
            self.acknowledge_layout()?;
        }
        Ok(())
    }

    fn retire_cues(&mut self) -> bool {
        let minimum = self.shared.minimum_generation.load(Ordering::Acquire);
        if !self.live || self.retired || self.context.generation_id >= minimum {
            return false;
        }
        self.retired = true;
        self.shared.feedback.lock().unwrap().drain(minimum);
        self.shared.trail.lock().unwrap().reset(None);
        self.animation = Animation::default();
        self.context.command = None;
        self.context.presentation = HudPresentation::None;
        true
    }

    fn paint(&mut self, now: Instant, repaint: bool, full: bool) -> ResultOf<()> {
        let retired = self.retire_cues();
        let expired = self.animation.expire_phase(now);
        if expired && self.chrome.compact {
            self.chrome.motion.request_frame(now);
        }
        let repaint = retired || (expired && !self.chrome.compact) || repaint;
        let scene = self.scene.as_ref().unwrap();
        let state = &scene.pill;
        let layout = self.layout.as_ref().unwrap();
        // A generation can retire between presentations, including while hidden.
        // Remove the pinned pixels from the retained base before uploading again.
        let clear_preview = self.retired && self.canvas_presentation != HudPresentation::None;
        if clear_preview {
            self.canvas = Some(Canvas::new(self.renderer.annotations(
                scene,
                self.workspace,
                &HudPresentation::None,
                layout.scale,
            )?));
            self.canvas_presentation = HudPresentation::None;
        }
        let full = full || clear_preview;
        let compact = self.chrome.compact;
        if compact && repaint {
            self.pill = Some(self.chrome.draw(
                self.layout.as_mut().unwrap(),
                &self.options,
                state,
                &self.animation,
                now,
                &mut self.renderer.fonts,
            )?);
        }
        let layout = self.layout.as_mut().unwrap();
        if self.animation.partial.is_empty() || compact {
            self.expanding_since = None;
        }
        if repaint && !compact {
            layout.muted = self.chrome.model.settings.muted;
            if *state == PillState::Listening && layout.card.is_none() {
                let fraction = if self.animation.partial.is_empty() {
                    0.
                } else if let Some(start) = self.expanding_since {
                    let t = now.saturating_duration_since(start).as_secs_f32()
                        / SPEECH_EXPANSION.as_secs_f32();
                    1. - (1. - t.min(1.)).powi(2)
                } else {
                    1.
                };
                if !layout.speech_width(fraction) {
                    self.expanding_since = None;
                }
            }
            self.chrome.ensure_panel_view(
                layout,
                &self.options,
                state,
                &mut self.renderer.fonts,
            )?;
            let text = match state {
                PillState::Editing => self.command.as_str(),
                PillState::Listening => &self.animation.partial,
                _ => "",
            };
            self.pill = Some(
                self.renderer
                    .pill(state, layout, text, self.animation.phase())?,
            );
        }
        let partial = self.windows.supports_partial_canvas_updates();
        let mut cues = self.animation.cues(now, partial);
        if !self.live
            || !self.transient
            || matches!(state, PillState::Reviewing(_))
            || self.context.presentation != HudPresentation::None
        {
            cues = Cues::default();
        } else if !self.retired {
            self.shared.trail.lock().unwrap().paint(now, &mut cues);
        }
        self.fading = !cues.trail.is_empty();
        if let Some(replay) = &self.replay
            && (!self.transient || !replay.paint(now, &mut cues))
        {
            self.replay = None;
        }
        let transition = self.replay_visible != self.replay.is_some();
        if transition {
            self.replay_visible = self.replay.is_some();
            let base = if self.replay_visible {
                Pixmap::new(self.workspace.width, self.workspace.height).unwrap()
            } else {
                self.renderer.annotations(
                    scene,
                    self.workspace,
                    &self.canvas_presentation,
                    layout.scale,
                )?
            };
            self.canvas = Some(Canvas::new(base));
        }
        let full = full || transition;
        let canvas = self.canvas.as_mut().unwrap();
        let damage = canvas.update(
            &mut self.renderer,
            cues,
            self.workspace,
            layout,
            &self.chrome,
        );
        let pill = self.pill.as_ref().unwrap();
        let panel_dirty = self.last_panel_gen != Some(self.chrome.panel_gen);
        if full || repaint || panel_dirty || !damage.is_empty() {
            let face = if matches!(state, PillState::Reviewing(_))
                || matches!(self.context.presentation, HudPresentation::Trusted(_))
            {
                FaceKind::Trusted
            } else if self.chrome.compact {
                FaceKind::Companion
            } else {
                FaceKind::Pill
            };
            let pill_input = self
                .chrome
                .input(layout)
                .filter(|_| *state != PillState::Terminated)
                .map(|rect| InputShape {
                    rect,
                    radius_px: if compact { 0 } else { layout.radius() },
                });
            let panel_input = self.chrome.view.as_ref().map(|p| InputShape {
                rect: Rect {
                    x: 0,
                    y: 0,
                    width: p.pixels.width(),
                    height: p.pixels.height(),
                },
                radius_px: p.radius_px,
            });
            self.windows.draw_update(DrawUpdate {
                canvas: (full || !damage.is_empty()).then_some(&canvas.pixels),
                damage: (!full).then_some(&damage),
                workspace: self.workspace,
                pill_bounds: layout.bounds,
                pill,
                panel: self.chrome.view.as_ref().map(|p| (&p.pixels, p.bounds)),
                panel_dirty,
                pill_dirty: repaint,
                pill_damage: None,
                dock_id: &self.dock_id,
                face,
                pill_input,
                panel_input,
            })?;
            self.last_panel_gen = Some(self.chrome.panel_gen);
        }
        Ok(())
    }

    fn finish_edit(&mut self) -> ResultOf<String> {
        self.desired_editing = false;
        self.set_focus(false)?;
        Ok(std::mem::take(&mut self.command))
    }

    fn emit(&mut self, event: OverlayEvent) -> ResultOf<()> {
        if self.chrome.open
            && matches!(
                event,
                OverlayEvent::StopClicked | OverlayEvent::BeginEdit | OverlayEvent::ResumeClicked
            )
        {
            self.chrome.close();
        }
        match event {
            OverlayEvent::StopClicked => {
                if self.replay.take().is_some() {
                    self.deferred = true;
                }
                // A disappearing focus target must never swallow Stop.
                let result = self.finish_edit();
                self.events.send(event);
                return result.map(drop);
            }
            OverlayEvent::BeginEdit if self.desired_editing => return Ok(()),
            _ => {}
        }
        self.events.send(event);
        Ok(())
    }

    fn click(
        &mut self,
        state: &PillState,
        local: (i32, i32),
        root: Option<(i32, i32)>,
        server: Option<(u32, bool)>,
        (source, captured_at, allow_companion_toggle): (InputSource, Instant, bool),
    ) -> ResultOf<()> {
        let Some(layout) = &self.layout else {
            return Ok(());
        };
        let now = Instant::now();
        let time = server.map(|(time, _)| time);
        let queued_before_marker = server.is_some_and(|(_, before)| before);
        let delta_ms = time
            .zip(self.pill_presented_time)
            .map(|(e, p)| e.wrapping_sub(p) as i32);
        let predates = queued_before_marker
            || delta_ms.is_some_and(|d| d < 0)
            || (time.is_none() && self.pill_presented_instant.is_some_and(|p| captured_at < p));
        let confirm_settled = self.confirm_ready(captured_at)
            && time
                .zip(self.confirm_presented_time)
                .is_none_or(|(event, presented)| {
                    (event.wrapping_sub(presented) as i32) >= LAYOUT_SETTLE.as_millis() as i32
                });
        let hits_stop = |(button, screen): (Rect, Rect)| match root {
            Some((x, y)) => screen.contains(x, y) && button.contains(local.0, local.1),
            None => button.contains(local.0, local.1),
        };
        let old_stop = self.prior_stops.iter().any(|prior| {
            let eligible = match time.zip(prior.replaced_at) {
                Some((e, r)) => {
                    let d = e.wrapping_sub(r) as i32;
                    let before_replace = d < 0
                        || (queued_before_marker
                            && prior.replaced_at == self.pill_presented_time
                            && d == 0);
                    let after_present = prior
                        .presented_at
                        .is_none_or(|p| (e.wrapping_sub(p) as i32) >= 0);
                    before_replace && after_present
                }
                None => captured_at < prior.expires,
            };
            eligible && hits_stop((prior.local, prior.screen))
        });
        let current = self.displayed == Some(layout.interactive(state));
        let displayed_stop =
            !current && !predates && self.displayed.and_then(|d| d.stop).is_some_and(hits_stop);
        // A queued X11 event carries both origins. Never authorize a
        // confirmation if its local coordinates belong to a different frame.
        let point = root.map_or(local, |(x, y)| {
            (
                x.saturating_sub(layout.bounds.x),
                y.saturating_sub(layout.bounds.y),
            )
        });
        let event = layout.hit_test(state, point.0, point.1, now, source);
        let stationary_stop_screen = root.is_some_and(|(x, y)| {
            self.prior_stops.iter().any(|prior| {
                prior.replaced_at == self.pill_presented_time
                    && prior.screen.contains(x, y)
                    && prior
                        .presented_at
                        .zip(time)
                        .is_none_or(|(p, e)| (e.wrapping_sub(p) as i32) >= 0)
            })
        });
        let current_stop = current
            && point == local
            && event == Some(OverlayEvent::StopClicked)
            && (!predates || stationary_stop_screen);
        if old_stop || displayed_stop || current_stop {
            return self.emit(OverlayEvent::StopClicked);
        }
        if self.hidden != 0
            || predates
            || point != local
            || !current
            || self.deferred
            || self.retired
            || !self.mapped
        {
            return Ok(());
        }
        if self.chrome.compact {
            if source == InputSource::Physical
                && allow_companion_toggle
                && !self.chrome.dragging()
                && self
                    .chrome
                    .input(layout)
                    .is_some_and(|r| r.contains(point.0, point.1))
            {
                self.chrome.toggle(&self.options.skin);
                self.redraw_chrome()?;
            }
            return Ok(());
        }
        if matches!(
            event,
            Some(OverlayEvent::ConfirmClicked(_) | OverlayEvent::AgentPermissionDecided { .. })
        ) && !confirm_settled
        {
            return Ok(());
        }
        if let Some(event) = event {
            self.emit(event)?;
        } else if source == InputSource::Physical
            && layout.contains(point.0, point.1)
            && Chrome::allows_panel(state, &self.context.presentation)
        {
            self.chrome.toggle(&self.options.skin);
            self.redraw_chrome()?;
        }
        Ok(())
    }

    fn poll(&mut self) -> ResultOf<()> {
        let inputs = self.windows.poll()?;
        let retired = self.retire_cues();
        let Some(scene) = &self.scene else {
            return Ok(());
        };
        let state = scene.pill.clone();
        let now = Instant::now();
        let countdown = state.countdown(now);
        let mut repaint = retired || self.countdown != countdown;
        if let PillState::Reviewing(prompt) = &state
            && now >= prompt.deadline
            && self.expired_presentation != Some(prompt.presentation_id)
        {
            self.expired_presentation = Some(prompt.presentation_id);
            self.emit(OverlayEvent::CancelClicked(prompt.review_id))?;
        }
        // Input coordinates are local to the bitmap visible at collection.
        // Commit any DPI/dock change once, after resolving this whole batch.
        let mut redraw = false;
        let panel_gen = self.chrome.panel_gen;
        let has_press = inputs.iter().any(|i| matches!(i, UiInput::Press(..)));
        for input in inputs {
            match input {
                UiInput::Redraw => redraw = true,
                UiInput::Click(x, y, source, captured_at) => {
                    self.click(
                        &state,
                        (x, y),
                        None,
                        None,
                        (source, captured_at, !has_press),
                    )?;
                }
                UiInput::RootClick {
                    source,
                    local,
                    root,
                    time,
                    predates,
                } => {
                    self.click(
                        &state,
                        local,
                        Some(root),
                        Some((time, predates)),
                        (source, now, !has_press),
                    )?;
                }
                _ if self.hidden != 0 => {}
                UiInput::PillClick(x, y)
                    if !self.chrome.compact
                        && Chrome::allows_panel(&state, &self.context.presentation) =>
                {
                    // Layer-shell can operate ordinary controls but cannot attest a decision.
                    let layout = self.layout.as_ref().unwrap();
                    if layout.contains(x, y) {
                        match layout.hit_test(&state, x, y, now, InputSource::Synthetic) {
                            Some(
                                event @ (OverlayEvent::StopClicked | OverlayEvent::ResumeClicked),
                            ) => self.emit(event)?,
                            None => self.chrome.toggle(&self.options.skin),
                            _ => {}
                        }
                        repaint = true;
                    }
                }
                UiInput::PanelClick(x, y) if self.last_panel_gen == Some(panel_gen) => {
                    if let Some(action) = self.chrome.panel_click(x, y) {
                        self.shared.actions.send(action);
                    }
                }
                UiInput::PanelScroll(rows) => repaint |= self.chrome.panel_scroll(rows),
                UiInput::PanelHover(point) => repaint |= self.chrome.panel_hover(point),
                UiInput::PanelDrag(x, y, end) => repaint |= self.chrome.panel_drag(x, y, end),
                UiInput::CardScroll(rows) => {
                    let layout = self.layout.as_mut().unwrap();
                    if let Some(card) = &mut layout.card {
                        repaint |= card.scroll_by(rows, layout.scale);
                    }
                }
                UiInput::Leave if self.chrome.compact => {
                    let layout = self.layout.as_ref().unwrap();
                    repaint |= self.chrome.hover(layout, None);
                }
                UiInput::CancelDrag if self.chrome.compact => {
                    self.chrome.cancel_drag();
                }
                UiInput::TogglePanel
                    if Chrome::allows_panel(&state, &self.context.presentation) =>
                {
                    self.chrome.toggle(&self.options.skin);
                    repaint = true;
                }
                UiInput::Press(x, y) | UiInput::Motion(x, y) | UiInput::Release(x, y)
                    if self.chrome.compact =>
                {
                    let layout = self.layout.as_ref().unwrap();
                    let hovered = self.chrome.motion.hovered;
                    if let Some(anchor) =
                        self.chrome
                            .pointer(&input, (x, y), layout, &self.options.skin)
                    {
                        self.options.anchor = anchor;
                        self.shared.actions.send(PanelAction::SetHudAnchor(anchor));
                    }
                    repaint |= hovered != self.chrome.motion.hovered
                        || matches!(input, UiInput::Release(..));
                }
                UiInput::Escape | UiInput::FocusLost if self.chrome.open => {
                    self.chrome.close();
                    repaint = true;
                }
                _ if self.desired_editing && !self.focused_editing => {}
                UiInput::Text(s) if self.desired_editing => {
                    self.command.extend(s.chars().filter(|c| !c.is_control()));
                    repaint = true;
                }
                UiInput::Backspace if self.desired_editing => {
                    self.command.pop();
                    repaint = true;
                }
                UiInput::Enter if self.desired_editing && !self.command.trim().is_empty() => {
                    let command = self.finish_edit()?;
                    self.emit(OverlayEvent::SubmitCommand(command))?;
                    repaint = true;
                }
                UiInput::Escape | UiInput::FocusLost if self.desired_editing => {
                    self.finish_edit()?;
                    self.emit(OverlayEvent::CancelEdit)?;
                    repaint = true;
                }
                UiInput::Escape => {
                    if let PillState::Reviewing(p) = &state {
                        self.emit(OverlayEvent::CancelClicked(p.review_id))?;
                    }
                }
                _ => {}
            }
        }
        repaint |= self.last_panel_gen != Some(self.chrome.panel_gen);
        // A redraw can displace another Stop after this batch has drained.
        for prior in &mut self.prior_stops {
            prior.drained = true;
        }
        self.prior_stops.retain(|p| !p.drained || now < p.expires);
        if redraw {
            return self.present(self.scene.clone().unwrap(), false);
        }
        if self.hidden != 0 {
            self.deferred |= repaint;
            return Ok(());
        }
        self.refresh(now, state, countdown, repaint)
    }

    fn present_ready(&mut self) -> ResultOf<()> {
        let scene = Scene {
            revision: 0,
            bounds: self.windows.workspace()?,
            shapes: vec![],
            pill: PillState::Ready,
        };
        self.live = true;
        self.present(scene, true)
    }

    fn relayout(&mut self) -> ResultOf<()> {
        if let Some(scene) = self.scene.clone() {
            self.present(scene, false)?;
        } else if self.chrome.model.recording.is_active() {
            self.present_ready()?;
        }
        Ok(())
    }

    fn redraw_chrome(&mut self) -> ResultOf<()> {
        if self.scene.is_none() {
            return Ok(());
        }
        if self.hidden > 0 {
            self.deferred = true;
            return Ok(());
        }
        self.paint(Instant::now(), true, false)?;
        self.acknowledge_layout()
    }

    fn wait_duration(&self, now: Instant) -> Option<Duration> {
        let mut wait = self.windows.poll_interval();
        let mut until = |at: Instant| {
            let delay = at.saturating_duration_since(now);
            wait = Some(wait.map_or(delay, |old| old.min(delay)));
        };
        let Some(scene) = &self.scene else {
            return wait;
        };
        for at in self
            .confirm_armed_at
            .into_iter()
            .chain(self.prior_stops.iter().map(|p| p.expires))
        {
            if at > now {
                until(at);
            }
        }
        if let PillState::Reviewing(prompt) = &scene.pill
            && self.expired_presentation != Some(prompt.presentation_id)
        {
            let left = prompt.deadline.saturating_duration_since(now);
            until(
                prompt.deadline
                    - Duration::from_secs(left.saturating_sub(Duration::from_nanos(1)).as_secs()),
            );
        }
        if self.hidden == 0 {
            if self.pending_remap || self.deferred {
                until(now + FRAME);
            }
            if self.chrome.compact
                && let Some(deadline) = self.chrome.motion.next
            {
                until(deadline);
            }
            let partial = self.windows.supports_partial_canvas_updates();
            let continuous = self.live
                && !self.retired
                && self.context.presentation == HudPresentation::None
                && self.transient
                && (self.fading || self.shared.trail.lock().unwrap().has_samples());
            if self.replay.is_some() || continuous || self.expanding_since.is_some() {
                until(self.next_frame);
            }
            if let Some(at) = self.animation.deadline(self.next_frame, partial) {
                until(at);
            }
        }
        wait
    }

    fn refresh(
        &mut self,
        now: Instant,
        state: PillState,
        countdown: Option<String>,
        mut repaint: bool,
    ) -> ResultOf<()> {
        let partial = self.windows.supports_partial_canvas_updates();
        let live = self.live && !self.retired;
        let pending = live && self.shared.feedback.lock().unwrap().has_pending();
        let trail = live && self.shared.trail.lock().unwrap().has_samples();
        let expanding = self.expanding_since.is_some() && now >= self.next_frame;
        let tick = expanding
            || (now >= self.next_frame
                && (self.replay.is_some()
                    || (live && (self.animation.active() || self.fading || trail))))
            || self
                .animation
                .deadline(self.next_frame, partial)
                .is_some_and(|at| at <= now);
        if tick || pending {
            if tick {
                self.next_frame = now + FRAME;
            }
            let changed = self.accept_pending(self.context.generation_id);
            if changed
                && self.chrome.compact
                && matches!(state, PillState::Running | PillState::Listening)
            {
                self.chrome.motion.request_frame(now);
            }
            repaint |= expanding || (changed && !self.chrome.compact);
        }
        if self.chrome.compact {
            if let Ok(Some(p)) = self.windows.pointer_position() {
                repaint |= self.chrome.hover(self.layout.as_ref().unwrap(), Some(p));
            }
            repaint |= self.chrome.motion.next.is_some_and(|at| now >= at);
        }
        if repaint
            || tick
            || pending
            || self.deferred
            || (self.pending_remap && self.animation.active())
        {
            self.paint(now, repaint || self.deferred, self.deferred)?;
            self.deferred = false;
            self.countdown = countdown;
        }
        if self.pending_remap
            && let Err(error) = self.set_mapped(true)
        {
            // A transient map failure must not terminate the polling worker.
            tracing::debug!(%error, "HUD remap still pending");
        }
        if let Err(error) = self.acknowledge_layout() {
            tracing::debug!(%error, "HUD presentation acknowledgement still pending");
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(super) struct PanelEvents(broadcast::Sender<PanelAction>);
impl Default for PanelEvents {
    fn default() -> Self {
        Self(broadcast::channel(64).0)
    }
}
impl PanelEvents {
    pub(super) fn send(&self, action: PanelAction) {
        let _ = self.0.send(action);
    }
    pub(super) fn stream(&self) -> BoxStream<'static, PanelAction> {
        Box::pin(futures::stream::unfold(
            self.0.subscribe(),
            |mut rx| async move {
                loop {
                    match rx.recv().await {
                        Ok(item) => return Some((item, rx)),
                        Err(broadcast::error::RecvError::Closed) => return None,
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    }
                }
            },
        ))
    }
}
