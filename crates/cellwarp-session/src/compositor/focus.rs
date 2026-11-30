//! Unified seat focus target for Wayland surfaces and X11 windows.
//!
//! The headless session hosts both native Wayland clients and Xwayland windows
//! (Proton and Nexus/GDK titles). Smithay implements the input target traits for
//! `WlSurface` and `X11Surface` separately, and the X11 implementation is what
//! issues `SetInputFocus` to the X server. Focusing the raw `wl_surface` of an
//! Xwayland window therefore delivers nothing to the X client: keys and pointers
//! are routed by the X server to whatever window holds X input focus, which stays
//! unset. This enum keeps both cases working through one focus type.

use smithay::backend::input::KeyState;
use smithay::input::keyboard::{KeyboardTarget, KeysymHandle, ModifiersState};
use smithay::input::pointer::{
    AxisFrame, ButtonEvent, GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
    GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent, GestureSwipeEndEvent,
    GestureSwipeUpdateEvent, MotionEvent, PointerTarget, RelativeMotionEvent,
};
use smithay::input::touch::{
    DownEvent, MotionEvent as TouchMotionEvent, OrientationEvent, ShapeEvent, TouchTarget, UpEvent,
};
use smithay::input::{Seat, SeatHandler};
use smithay::reexports::wayland_server::protocol::wl_surface::WlSurface;
use smithay::utils::{IsAlive, Serial};
use smithay::wayland::seat::WaylandFocus;
use smithay::xwayland::xwm::X11Surface;

/// What currently has input focus in the headless seat.
#[derive(Clone, Debug, PartialEq)]
pub enum FocusTarget {
    /// A native Wayland surface (xdg toplevel, popup, or subsurface).
    Wayland(WlSurface),
    /// An Xwayland-managed X11 window (Proton / Nexus GDK titles).
    X11(X11Surface),
}

impl FocusTarget {
    /// The underlying Wayland surface, when this target has one.
    pub fn wl_surface(&self) -> Option<WlSurface> {
        match self {
            Self::Wayland(surface) => Some(surface.clone()),
            Self::X11(window) => window.wl_surface(),
        }
    }
}

impl IsAlive for FocusTarget {
    fn alive(&self) -> bool {
        match self {
            Self::Wayland(surface) => surface.alive(),
            Self::X11(window) => window.alive(),
        }
    }
}

impl<D: SeatHandler + 'static> KeyboardTarget<D> for FocusTarget {
    fn enter(
        &self,
        seat: &Seat<D>,
        data: &mut D,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        match self {
            Self::Wayland(surface) => KeyboardTarget::<D>::enter(surface, seat, data, keys, serial),
            Self::X11(window) => KeyboardTarget::<D>::enter(window, seat, data, keys, serial),
        }
    }

    fn leave(&self, seat: &Seat<D>, data: &mut D, serial: Serial) {
        match self {
            Self::Wayland(surface) => KeyboardTarget::<D>::leave(surface, seat, data, serial),
            Self::X11(window) => KeyboardTarget::<D>::leave(window, seat, data, serial),
        }
    }

    fn key(
        &self,
        seat: &Seat<D>,
        data: &mut D,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        match self {
            Self::Wayland(surface) => {
                KeyboardTarget::<D>::key(surface, seat, data, key, state, serial, time);
            }
            Self::X11(window) => {
                KeyboardTarget::<D>::key(window, seat, data, key, state, serial, time);
            }
        }
    }

    fn modifiers(&self, seat: &Seat<D>, data: &mut D, modifiers: ModifiersState, serial: Serial) {
        match self {
            Self::Wayland(surface) => {
                KeyboardTarget::<D>::modifiers(surface, seat, data, modifiers, serial);
            }
            Self::X11(window) => {
                KeyboardTarget::<D>::modifiers(window, seat, data, modifiers, serial);
            }
        }
    }
}

impl<D: SeatHandler + 'static> PointerTarget<D> for FocusTarget {
    fn enter(&self, seat: &Seat<D>, data: &mut D, event: &MotionEvent) {
        match self {
            Self::Wayland(surface) => PointerTarget::<D>::enter(surface, seat, data, event),
            Self::X11(window) => PointerTarget::<D>::enter(window, seat, data, event),
        }
    }

    fn motion(&self, seat: &Seat<D>, data: &mut D, event: &MotionEvent) {
        match self {
            Self::Wayland(surface) => PointerTarget::<D>::motion(surface, seat, data, event),
            Self::X11(window) => PointerTarget::<D>::motion(window, seat, data, event),
        }
    }

    fn relative_motion(&self, seat: &Seat<D>, data: &mut D, event: &RelativeMotionEvent) {
        match self {
            Self::Wayland(surface) => {
                PointerTarget::<D>::relative_motion(surface, seat, data, event);
            }
            Self::X11(window) => PointerTarget::<D>::relative_motion(window, seat, data, event),
        }
    }

    fn button(&self, seat: &Seat<D>, data: &mut D, event: &ButtonEvent) {
        match self {
            Self::Wayland(surface) => PointerTarget::<D>::button(surface, seat, data, event),
            Self::X11(window) => PointerTarget::<D>::button(window, seat, data, event),
        }
    }

    fn axis(&self, seat: &Seat<D>, data: &mut D, frame: AxisFrame) {
        match self {
            Self::Wayland(surface) => PointerTarget::<D>::axis(surface, seat, data, frame),
            Self::X11(window) => PointerTarget::<D>::axis(window, seat, data, frame),
        }
    }

    fn frame(&self, seat: &Seat<D>, data: &mut D) {
        match self {
            Self::Wayland(surface) => PointerTarget::<D>::frame(surface, seat, data),
            Self::X11(window) => PointerTarget::<D>::frame(window, seat, data),
        }
    }

    fn gesture_swipe_begin(&self, seat: &Seat<D>, data: &mut D, event: &GestureSwipeBeginEvent) {
        match self {
            Self::Wayland(surface) => {
                PointerTarget::<D>::gesture_swipe_begin(surface, seat, data, event);
            }
            Self::X11(window) => {
                PointerTarget::<D>::gesture_swipe_begin(window, seat, data, event);
            }
        }
    }

    fn gesture_swipe_update(&self, seat: &Seat<D>, data: &mut D, event: &GestureSwipeUpdateEvent) {
        match self {
            Self::Wayland(surface) => {
                PointerTarget::<D>::gesture_swipe_update(surface, seat, data, event);
            }
            Self::X11(window) => {
                PointerTarget::<D>::gesture_swipe_update(window, seat, data, event);
            }
        }
    }

    fn gesture_swipe_end(&self, seat: &Seat<D>, data: &mut D, event: &GestureSwipeEndEvent) {
        match self {
            Self::Wayland(surface) => {
                PointerTarget::<D>::gesture_swipe_end(surface, seat, data, event);
            }
            Self::X11(window) => PointerTarget::<D>::gesture_swipe_end(window, seat, data, event),
        }
    }

    fn gesture_pinch_begin(&self, seat: &Seat<D>, data: &mut D, event: &GesturePinchBeginEvent) {
        match self {
            Self::Wayland(surface) => {
                PointerTarget::<D>::gesture_pinch_begin(surface, seat, data, event);
            }
            Self::X11(window) => {
                PointerTarget::<D>::gesture_pinch_begin(window, seat, data, event);
            }
        }
    }

    fn gesture_pinch_update(&self, seat: &Seat<D>, data: &mut D, event: &GesturePinchUpdateEvent) {
        match self {
            Self::Wayland(surface) => {
                PointerTarget::<D>::gesture_pinch_update(surface, seat, data, event);
            }
            Self::X11(window) => {
                PointerTarget::<D>::gesture_pinch_update(window, seat, data, event);
            }
        }
    }

    fn gesture_pinch_end(&self, seat: &Seat<D>, data: &mut D, event: &GesturePinchEndEvent) {
        match self {
            Self::Wayland(surface) => {
                PointerTarget::<D>::gesture_pinch_end(surface, seat, data, event);
            }
            Self::X11(window) => PointerTarget::<D>::gesture_pinch_end(window, seat, data, event),
        }
    }

    fn gesture_hold_begin(&self, seat: &Seat<D>, data: &mut D, event: &GestureHoldBeginEvent) {
        match self {
            Self::Wayland(surface) => {
                PointerTarget::<D>::gesture_hold_begin(surface, seat, data, event);
            }
            Self::X11(window) => {
                PointerTarget::<D>::gesture_hold_begin(window, seat, data, event);
            }
        }
    }

    fn gesture_hold_end(&self, seat: &Seat<D>, data: &mut D, event: &GestureHoldEndEvent) {
        match self {
            Self::Wayland(surface) => {
                PointerTarget::<D>::gesture_hold_end(surface, seat, data, event);
            }
            Self::X11(window) => PointerTarget::<D>::gesture_hold_end(window, seat, data, event),
        }
    }

    fn leave(&self, seat: &Seat<D>, data: &mut D, serial: Serial, time: u32) {
        match self {
            Self::Wayland(surface) => PointerTarget::<D>::leave(surface, seat, data, serial, time),
            Self::X11(window) => PointerTarget::<D>::leave(window, seat, data, serial, time),
        }
    }
}

impl<D: SeatHandler + 'static> TouchTarget<D> for FocusTarget {
    fn down(&self, seat: &Seat<D>, data: &mut D, event: &DownEvent, seq: Serial) {
        match self {
            Self::Wayland(surface) => TouchTarget::<D>::down(surface, seat, data, event, seq),
            Self::X11(window) => TouchTarget::<D>::down(window, seat, data, event, seq),
        }
    }

    fn up(&self, seat: &Seat<D>, data: &mut D, event: &UpEvent, seq: Serial) {
        match self {
            Self::Wayland(surface) => TouchTarget::<D>::up(surface, seat, data, event, seq),
            Self::X11(window) => TouchTarget::<D>::up(window, seat, data, event, seq),
        }
    }

    fn motion(&self, seat: &Seat<D>, data: &mut D, event: &TouchMotionEvent, seq: Serial) {
        match self {
            Self::Wayland(surface) => TouchTarget::<D>::motion(surface, seat, data, event, seq),
            Self::X11(window) => TouchTarget::<D>::motion(window, seat, data, event, seq),
        }
    }

    fn frame(&self, seat: &Seat<D>, data: &mut D, seq: Serial) {
        match self {
            Self::Wayland(surface) => TouchTarget::<D>::frame(surface, seat, data, seq),
            Self::X11(window) => TouchTarget::<D>::frame(window, seat, data, seq),
        }
    }

    fn cancel(&self, seat: &Seat<D>, data: &mut D, seq: Serial) {
        match self {
            Self::Wayland(surface) => TouchTarget::<D>::cancel(surface, seat, data, seq),
            Self::X11(window) => TouchTarget::<D>::cancel(window, seat, data, seq),
        }
    }

    fn shape(&self, seat: &Seat<D>, data: &mut D, event: &ShapeEvent, seq: Serial) {
        match self {
            Self::Wayland(surface) => TouchTarget::<D>::shape(surface, seat, data, event, seq),
            Self::X11(window) => TouchTarget::<D>::shape(window, seat, data, event, seq),
        }
    }

    fn orientation(&self, seat: &Seat<D>, data: &mut D, event: &OrientationEvent, seq: Serial) {
        match self {
            Self::Wayland(surface) => {
                TouchTarget::<D>::orientation(surface, seat, data, event, seq);
            }
            Self::X11(window) => {
                TouchTarget::<D>::orientation(window, seat, data, event, seq);
            }
        }
    }
}

impl WaylandFocus for FocusTarget {
    fn wl_surface(&self) -> Option<std::borrow::Cow<'_, WlSurface>> {
        match self {
            Self::Wayland(surface) => Some(std::borrow::Cow::Borrowed(surface)),
            Self::X11(window) => window.wl_surface().map(std::borrow::Cow::Owned),
        }
    }

    fn same_client_as(
        &self,
        object_id: &smithay::reexports::wayland_server::backend::ObjectId,
    ) -> bool {
        use smithay::reexports::wayland_server::Resource;
        self.wl_surface()
            .map(|surface| surface.id().same_client_as(object_id))
            .unwrap_or(false)
    }
}
