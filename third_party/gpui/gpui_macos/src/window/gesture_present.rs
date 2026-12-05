//! Presents a window synchronously while a trackpad gesture moves it.
//!
//! A `CAMetalDisplayLink` frame reaches the display several refreshes after
//! the link asks for it. While a scroll or pinch gesture is moving the window,
//! the window instead draws right after each event that dirties it and
//! presents with the Core Animation transaction, so its native views move in
//! the same transaction as its GPUI content. The display link comes back once
//! the gesture and its momentum end. `ARDIA_GPUI_GESTURE_PRESENT=0` turns this
//! off.

use super::{FrameSource, MacWindowState, frame_drawable, native_views, record_latency_input};
use crate::{GesturePhase, GestureTransition, MetalFrames};
use gpui::{
    DispatchEventResult, FrameRequestSource, PlatformFrameSignal, PlatformInput,
    RequestFrameOptions,
};
use objc2::{Message, msg_send, runtime::AnyObject};
use objc2_app_kit::{NSEventPhase, NSEventType};
use parking_lot::{Mutex, MutexGuard};
use std::{rc::Rc, sync::atomic::Ordering};

fn gesture_phase(native_event: *mut AnyObject) -> Option<GesturePhase> {
    let event_type: NSEventType = unsafe { msg_send![native_event, type] };
    let momentum = match event_type {
        NSEventType::ScrollWheel => {
            let momentum: NSEventPhase = unsafe { msg_send![native_event, momentumPhase] };
            momentum
        }
        NSEventType::Magnify => NSEventPhase::None,
        _ => return None,
    };
    let phase: NSEventPhase = unsafe { msg_send![native_event, phase] };
    Some(GesturePhase::from_bits(phase.0 as u64, momentum.0 as u64))
}

fn metal_frames(state: &MacWindowState) -> Option<Rc<MetalFrames>> {
    match &state.frame_source {
        FrameSource::Metal(metal_frames) => Some(metal_frames.clone()),
        FrameSource::DisplayLink(_) => None,
    }
}

/// Dispatches `event`, read from `native_event`, to GPUI with the window's
/// lock released, then presents it if it moves a gesture. A scroll or pinch is
/// timed for the latency log. An event AppKit delivers while another is being
/// dispatched is dropped, returning `None`, as GPUI doesn't dispatch events
/// reentrantly.
pub(super) fn dispatch_event(
    window_state: &Rc<Mutex<MacWindowState>>,
    mut lock: MutexGuard<'_, MacWindowState>,
    native_event: *mut AnyObject,
    event: PlatformInput,
) -> Option<DispatchEventResult> {
    let mut callback = lock.event_callback.take()?;
    let metal_frames = metal_frames(&lock);
    if let Some(metal_frames) = &metal_frames {
        metal_frames.begin_dispatch();
        record_latency_input(metal_frames, native_event, Some(&event));
    }
    drop(lock);
    let result = callback(event);
    window_state.lock().event_callback = Some(callback);
    if let Some(metal_frames) = &metal_frames {
        metal_frames.end_dispatch(result.invalidated);
    }
    if let Some(phase) = gesture_phase(native_event) {
        after_dispatch(window_state, phase);
    }
    Some(result)
}

fn after_dispatch(window_state: &Rc<Mutex<MacWindowState>>, phase: GesturePhase) {
    let Some(metal_frames) = metal_frames(&window_state.lock()) else {
        return;
    };
    if metal_frames.gesture_after_event(phase) == GestureTransition::Enter {
        let mut lock = window_state.lock();
        lock.stop_display_link();
        let refresh_interval = refresh_interval(&lock);
        metal_frames.enter_gesture_mode(&mut lock.renderer, refresh_interval);
    }
    present_if_due(window_state, &metal_frames);
}

pub(super) fn present_if_due(
    window_state: &Rc<Mutex<MacWindowState>>,
    metal_frames: &Rc<MetalFrames>,
) {
    if !metal_frames.is_in_gesture_mode() {
        return;
    }
    {
        let mut lock = window_state.lock();
        if lock.closed.load(Ordering::Acquire) || lock.keeps_drawables_parked() {
            lock.exit_gesture_mode();
            return;
        }
    }
    if metal_frames.gesture_frame_due() {
        draw(window_state, metal_frames);
    }
    schedule_tick(window_state, metal_frames);
}

pub(super) fn schedule_immediate(
    window_state: &Rc<Mutex<MacWindowState>>,
    metal_frames: &Rc<MetalFrames>,
) {
    let lock = window_state.lock();
    let foreground_executor = lock.foreground_executor.clone();
    drop(lock);
    let window_state = Rc::downgrade(window_state);
    let metal_frames = Rc::clone(metal_frames);
    foreground_executor
        .spawn(async move {
            if let Some(window_state) = window_state.upgrade() {
                present_if_due(&window_state, &metal_frames);
            }
        })
        .detach();
}

pub(super) fn refresh_interval(state: &MacWindowState) -> f64 {
    let screen: *mut AnyObject = unsafe { msg_send![state.native_window, screen] };
    if screen.is_null() {
        return 0.0;
    }
    unsafe { msg_send![screen, minimumRefreshInterval] }
}

fn draw(window_state: &Rc<Mutex<MacWindowState>>, metal_frames: &MetalFrames) {
    let signal_at = PlatformFrameSignal::capture(scheduler::Instant::now);
    let drawable = frame_drawable::with_unlocked(
        window_state,
        |state| {
            if state.closed.load(Ordering::Acquire)
                || state.keeps_drawables_parked()
                || !state.deferred_presents.is_empty()
            {
                return None;
            }
            state.request_frame_callback.as_ref()?;
            state.renderer.layer().map(|layer| layer.retain())
        },
        |layer| layer.nextDrawable(),
    );
    let Some(Some(drawable)) = drawable else {
        return;
    };
    let mut lock = window_state.lock();
    if lock.closed.load(Ordering::Acquire) || lock.keeps_drawables_parked() {
        lock.exit_gesture_mode();
        return;
    }
    let Some(mut callback) = lock.request_frame_callback.take() else {
        return;
    };
    if metal_frames.is_attached() {
        lock.request_frame_callback = Some(callback);
        return;
    }
    metal_frames.begin_gesture_frame(&drawable);
    lock.frame_drawable_discarded = false;
    lock.in_frame_callback = true;
    lock.last_present_deferred = false;
    lock.renderer.set_display_link_attached(true);
    lock.renderer.set_frame_drawable(Some(drawable));
    let force_render = lock.take_force_render_after_unpark();
    drop(lock);
    frame_drawable::in_transaction(|| {
        callback(RequestFrameOptions {
            signal_at,
            signal_source: FrameRequestSource::NativeCallback,
            force_render,
            ..Default::default()
        })
    });
    frame_drawable::flush_transaction();
    let mut lock = window_state.lock();
    lock.in_frame_callback = false;
    if lock.deferred_presents.is_empty() {
        lock.flush_pending_traffic_light();
    }
    lock.request_frame_callback = Some(callback);
    let deferred = lock.last_present_deferred;
    let discarded = std::mem::take(&mut lock.frame_drawable_discarded);
    let used_drawable = if metal_frames.is_attached() {
        true
    } else {
        let unused = lock.renderer.set_frame_drawable(None);
        lock.renderer.set_display_link_attached(false);
        !discarded && unused.is_none()
    };
    drop(lock);
    metal_frames.end_gesture_frame(used_drawable, deferred);
    native_views::check_pointer_after_frame(window_state);
}

pub(super) fn schedule_tick(window_state: &Rc<Mutex<MacWindowState>>, metal_frames: &MetalFrames) {
    let Some(delay) = metal_frames.schedule_gesture_tick() else {
        return;
    };
    let lock = window_state.lock();
    let foreground_executor = lock.foreground_executor.clone();
    let background_executor = lock.background_executor.clone();
    drop(lock);
    let window_state = Rc::downgrade(window_state);
    foreground_executor
        .spawn(async move {
            background_executor.timer(delay).await;
            if let Some(window_state) = window_state.upgrade() {
                tick(&window_state);
            }
        })
        .detach();
}

fn tick(window_state: &Rc<Mutex<MacWindowState>>) {
    let metal_frames = {
        let mut lock = window_state.lock();
        let Some(metal_frames) = metal_frames(&lock) else {
            return;
        };
        if lock.closed.load(Ordering::Acquire) || lock.keeps_drawables_parked() {
            metal_frames.gesture_tick_fired();
            lock.exit_gesture_mode();
            return;
        }
        metal_frames
    };
    metal_frames.gesture_tick_fired();
    if metal_frames.gesture_tick() == GestureTransition::Exit {
        frame_drawable::flush_transaction();
        let mut lock = window_state.lock();
        metal_frames.exit_gesture_mode(&mut lock.renderer);
        lock.start_display_link(window_state);
        return;
    }
    present_if_due(window_state, &metal_frames);
}
