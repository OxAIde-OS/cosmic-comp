//! Input backend for Redox: reads the input scheme's consumer (the same event stream Orbital reads) and
//! turns it into smithay input events. Used by the KMS backend of cosmic-comp when it runs without Orbital.
//!
//! Events are `orbclient`-encoded (`code`, `a`, `b`), decoded here so that this crate needs no extra dependency.

use std::{
    cell::Cell,
    fs::File,
    io::{self, Read},
    path::PathBuf,
    rc::Rc,
    time::Instant,
};

use calloop::{
    EventSource, Interest, Mode, Poll, PostAction, Readiness, Token, TokenFactory,
    generic::Generic,
};

use crate::backend::input::{
    AbsolutePositionEvent, Axis, AxisRelativeDirection, AxisSource, ButtonState, Device,
    DeviceCapability, Event, InputBackend, InputEvent, KeyState, KeyboardKeyEvent, Keycode,
    PointerAxisEvent, PointerButtonEvent, PointerMotionAbsoluteEvent, PointerMotionEvent,
    UnusedEvent,
};

const EVENT_KEY: i64 = 1;
const EVENT_MOUSE: i64 = 2;
const EVENT_BUTTON: i64 = 3;
const EVENT_SCROLL: i64 = 4;
const EVENT_FOCUS: i64 = 6;
const EVENT_MOUSE_RELATIVE: i64 = 11;

/// ESTALE: the display this consumer belonged to was replaced.
const ESTALE: i32 = 116;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawEvent {
    code: i64,
    a: i64,
    b: i64,
}

/// The consumer's VT was activated (`focused`) or deactivated (inputd `consumer/focus`, OxAIde-OS/base#35).
#[derive(Debug, Clone, Copy)]
pub struct RedoxFocusEvent {
    pub focused: bool,
}

/// Marker used to define the `InputBackend` types for the Redox input backend.
#[derive(Debug)]
pub struct RedoxInput;

/// The input scheme merges all devices into one stream: one virtual device.
#[derive(PartialEq, Eq, Hash, Debug, Clone, Copy)]
pub struct RedoxVirtualDevice;

impl Device for RedoxVirtualDevice {
    fn id(&self) -> String {
        String::from("redox-input")
    }
    fn name(&self) -> String {
        String::from("Redox input scheme")
    }
    fn has_capability(&self, capability: DeviceCapability) -> bool {
        matches!(capability, DeviceCapability::Keyboard | DeviceCapability::Pointer)
    }
    fn usb_id(&self) -> Option<(u32, u32)> {
        None
    }
    fn syspath(&self) -> Option<PathBuf> {
        None
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RedoxKeyboardEvent {
    time: u64,
    key: u32,
    count: u32,
    state: KeyState,
}

impl Event<RedoxInput> for RedoxKeyboardEvent {
    fn time(&self) -> u64 {
        self.time
    }
    fn device(&self) -> RedoxVirtualDevice {
        RedoxVirtualDevice
    }
}

impl KeyboardKeyEvent<RedoxInput> for RedoxKeyboardEvent {
    fn key_code(&self) -> Keycode {
        (self.key + 8).into()
    }
    fn state(&self) -> KeyState {
        self.state
    }
    fn count(&self) -> u32 {
        self.count
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RedoxMotionEvent {
    time: u64,
    dx: f64,
    dy: f64,
}

impl Event<RedoxInput> for RedoxMotionEvent {
    fn time(&self) -> u64 {
        self.time
    }
    fn device(&self) -> RedoxVirtualDevice {
        RedoxVirtualDevice
    }
}

impl PointerMotionEvent<RedoxInput> for RedoxMotionEvent {
    fn delta_x(&self) -> f64 {
        self.dx
    }
    fn delta_y(&self) -> f64 {
        self.dy
    }
    fn delta_x_unaccel(&self) -> f64 {
        self.dx
    }
    fn delta_y_unaccel(&self) -> f64 {
        self.dy
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RedoxAbsoluteEvent {
    time: u64,
    x: f64,
    y: f64,
    /// Size of the area the absolute coordinates refer to.
    size: (i32, i32),
}

impl Event<RedoxInput> for RedoxAbsoluteEvent {
    fn time(&self) -> u64 {
        self.time
    }
    fn device(&self) -> RedoxVirtualDevice {
        RedoxVirtualDevice
    }
}

impl PointerMotionAbsoluteEvent<RedoxInput> for RedoxAbsoluteEvent {}
impl AbsolutePositionEvent<RedoxInput> for RedoxAbsoluteEvent {
    fn x(&self) -> f64 {
        self.x
    }
    fn y(&self) -> f64 {
        self.y
    }
    fn x_transformed(&self, width: i32) -> f64 {
        (self.x / self.size.0.max(1) as f64 * width as f64).max(0.0)
    }
    fn y_transformed(&self, height: i32) -> f64 {
        (self.y / self.size.1.max(1) as f64 * height as f64).max(0.0)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RedoxButtonEvent {
    time: u64,
    code: u32,
    state: ButtonState,
}

impl Event<RedoxInput> for RedoxButtonEvent {
    fn time(&self) -> u64 {
        self.time
    }
    fn device(&self) -> RedoxVirtualDevice {
        RedoxVirtualDevice
    }
}

impl PointerButtonEvent<RedoxInput> for RedoxButtonEvent {
    fn button_code(&self) -> u32 {
        self.code
    }
    fn state(&self) -> ButtonState {
        self.state
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RedoxAxisEvent {
    time: u64,
    x: i32,
    y: i32,
}

impl Event<RedoxInput> for RedoxAxisEvent {
    fn time(&self) -> u64 {
        self.time
    }
    fn device(&self) -> RedoxVirtualDevice {
        RedoxVirtualDevice
    }
}

impl PointerAxisEvent<RedoxInput> for RedoxAxisEvent {
    fn source(&self) -> AxisSource {
        AxisSource::Wheel
    }
    fn amount(&self, _axis: Axis) -> Option<f64> {
        None
    }
    // Same convention as the winit/Orbital path: one line = 120, positive y scrolls up.
    fn amount_v120(&self, axis: Axis) -> Option<f64> {
        Some(match axis {
            Axis::Horizontal => -(self.x as f64) * 120.0,
            Axis::Vertical => -(self.y as f64) * 120.0,
        })
    }
    fn relative_direction(&self, _axis: Axis) -> AxisRelativeDirection {
        AxisRelativeDirection::Identical
    }
}

impl InputBackend for RedoxInput {
    type Device = RedoxVirtualDevice;
    type KeyboardKeyEvent = RedoxKeyboardEvent;
    type PointerAxisEvent = RedoxAxisEvent;
    type PointerButtonEvent = RedoxButtonEvent;
    type PointerMotionEvent = RedoxMotionEvent;
    type PointerMotionAbsoluteEvent = RedoxAbsoluteEvent;

    type GestureSwipeBeginEvent = UnusedEvent;
    type GestureSwipeUpdateEvent = UnusedEvent;
    type GestureSwipeEndEvent = UnusedEvent;
    type GesturePinchBeginEvent = UnusedEvent;
    type GesturePinchUpdateEvent = UnusedEvent;
    type GesturePinchEndEvent = UnusedEvent;
    type GestureHoldBeginEvent = UnusedEvent;
    type GestureHoldEndEvent = UnusedEvent;

    type TouchDownEvent = UnusedEvent;
    type TouchUpEvent = UnusedEvent;
    type TouchMotionEvent = UnusedEvent;
    type TouchCancelEvent = UnusedEvent;
    type TouchFrameEvent = UnusedEvent;
    type TabletToolAxisEvent = UnusedEvent;
    type TabletToolProximityEvent = UnusedEvent;
    type TabletToolTipEvent = UnusedEvent;
    type TabletToolButtonEvent = UnusedEvent;

    type SwitchToggleEvent = UnusedEvent;

    type SpecialEvent = RedoxFocusEvent;
}

/// Orbital's key scancodes (PS/2 set 1 based, `orbclient::K_*`) to Linux evdev key codes.
pub fn scancode_to_evdev(scancode: u8) -> Option<u32> {
    Some(match scancode {
        // 0x01..=0x58 are the same numbers in evdev, apart from the keys handled below
        0x01..=0x44 | 0x57 | 0x58 => scancode as u32,
        0x45 => 69,  // NumLock
        0x46 => 70,  // ScrollLock
        0x47 => 102, // Home
        0x48 => 103, // Up
        0x49 => 104, // PageUp
        0x4B => 105, // Left
        0x4D => 106, // Right
        0x4F => 107, // End
        0x50 => 108, // Down
        0x51 => 109, // PageDown
        0x52 => 110, // Insert
        0x53 => 111, // Delete
        0x5B => 125, // Left super
        0x5C => 126, // Right super
        0x5D => 127, // Menu (compose)
        0x64 => 100, // AltGr / right alt (orbclient also uses it for right ctrl)
        0x70 => 82,  // KP0
        0x71 => 79,
        0x72 => 80,
        0x73 => 81,
        0x74 => 75,
        0x75 => 76,
        0x76 => 77,
        0x77 => 71,
        0x78 => 72,
        0x79 => 73,  // KP9
        0x7a => 83,  // KP.
        0x7b => 74,  // KP-
        0x7c => 78,  // KP+
        0x7d => 55,  // KP*
        0x7e => 98,  // KP/
        0x7f => 96,  // KP Enter
        _ => return None,
    })
}

/// Event source reading the input scheme consumer.
pub struct RedoxInputBackend {
    source: Generic<File>,
    start: Instant,
    buttons: u8,
    pressed: u32,
    /// Area the absolute pointer coordinates refer to (the screen), updated by the backend owner.
    pub abs_size: Rc<Cell<(i32, i32)>>,
    added: bool,
    /// raw events seen: [key, mouse abs, mouse rel, button, scroll, other]
    seen: [u64; 6],
    last_report: Instant,
    reported_total: u64,
}

impl RedoxInputBackend {
    /// `consumer` is the opened (non-blocking) `/scheme/input/consumer` file.
    pub fn new(consumer: File) -> Self {
        Self {
            source: Generic::new(consumer, Interest::READ, Mode::Level),
            start: Instant::now(),
            buttons: 0,
            pressed: 0,
            abs_size: Rc::new(Cell::new((1920, 1080))),
            added: false,
            seen: [0; 6],
            last_report: Instant::now(),
            reported_total: 0,
        }
    }
}

impl EventSource for RedoxInputBackend {
    type Event = InputEvent<RedoxInput>;
    type Metadata = ();
    type Ret = ();
    type Error = io::Error;

    fn process_events<F>(
        &mut self,
        _readiness: Readiness,
        _token: Token,
        mut callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        if !self.added {
            self.added = true;
            callback(InputEvent::DeviceAdded { device: RedoxVirtualDevice }, &mut ());
        }
        let total: u64 = self.seen.iter().sum();
        if total != self.reported_total && self.last_report.elapsed().as_secs() >= 5 {
            tracing::warn!(
                "Redox input: events so far key={} abs={} rel={} button={} scroll={} other={}",
                self.seen[0], self.seen[1], self.seen[2], self.seen[3], self.seen[4], self.seen[5]
            );
            self.last_report = Instant::now();
            self.reported_total = total;
        }
        loop {
            let mut raw = [RawEvent::default(); 16];
            let bytes = unsafe {
                std::slice::from_raw_parts_mut(
                    raw.as_mut_ptr().cast::<u8>(),
                    std::mem::size_of_val(&raw),
                )
            };
            // SAFETY: the file is only read, never dropped or replaced while borrowed
            let file = unsafe { self.source.get_mut() };
            let n = match file.read(bytes) {
                Ok(0) => return Ok(PostAction::Continue),
                Ok(n) => n / std::mem::size_of::<RawEvent>(),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(PostAction::Continue),
                Err(e) if e.raw_os_error() == Some(ESTALE) => {
                    // A new display replaced ours; the session keeps its own fds, nothing to do for input.
                    return Ok(PostAction::Continue);
                }
                Err(e) => return Err(e),
            };
            let time = self.start.elapsed().as_millis() as u64;
            for ev in &raw[..n] {
                // Bring-up diagnostics (warn level: the comp's logger caps its own crates at warn): the first
                // event of each kind, and a summary every 5 s while events arrive.
                let kind = match ev.code {
                    EVENT_KEY => 0,
                    EVENT_MOUSE => 1,
                    EVENT_MOUSE_RELATIVE => 2,
                    EVENT_BUTTON => 3,
                    EVENT_SCROLL => 4,
                    _ => 5,
                };
                if self.seen[kind] == 0 {
                    tracing::warn!("Redox input: first event of kind {} (code {}, a={}, b={})", kind, ev.code, ev.a, ev.b);
                }
                self.seen[kind] += 1;
                match ev.code {
                    EVENT_KEY => {
                        let scancode = ev.b as u8;
                        let pressed = ev.b & (1 << 8) != 0;
                        if let Some(key) = scancode_to_evdev(scancode) {
                            if pressed {
                                self.pressed += 1;
                            } else {
                                self.pressed = self.pressed.saturating_sub(1);
                            }
                            callback(
                                InputEvent::Keyboard {
                                    event: RedoxKeyboardEvent {
                                        time,
                                        key,
                                        count: self.pressed,
                                        state: if pressed { KeyState::Pressed } else { KeyState::Released },
                                    },
                                },
                                &mut (),
                            );
                        }
                    }
                    EVENT_MOUSE_RELATIVE => callback(
                        InputEvent::PointerMotion {
                            event: RedoxMotionEvent { time, dx: ev.a as i32 as f64, dy: ev.b as i32 as f64 },
                        },
                        &mut (),
                    ),
                    EVENT_MOUSE => callback(
                        InputEvent::PointerMotionAbsolute {
                            event: RedoxAbsoluteEvent {
                                time,
                                x: ev.a as i32 as f64,
                                y: ev.b as i32 as f64,
                                size: self.abs_size.get(),
                            },
                        },
                        &mut (),
                    ),
                    EVENT_BUTTON => {
                        let now = (ev.a & 7) as u8;
                        let changed = now ^ self.buttons;
                        self.buttons = now;
                        // left, middle, right -> BTN_LEFT, BTN_MIDDLE, BTN_RIGHT
                        for (bit, code) in [(1u8, 0x110u32), (2, 0x112), (4, 0x111)] {
                            if changed & bit != 0 {
                                callback(
                                    InputEvent::PointerButton {
                                        event: RedoxButtonEvent {
                                            time,
                                            code,
                                            state: if now & bit != 0 { ButtonState::Pressed } else { ButtonState::Released },
                                        },
                                    },
                                    &mut (),
                                );
                            }
                        }
                    }
                    EVENT_SCROLL => callback(
                        InputEvent::PointerAxis {
                            event: RedoxAxisEvent { time, x: ev.a as i32, y: ev.b as i32 },
                        },
                        &mut (),
                    ),
                    EVENT_FOCUS => callback(
                        InputEvent::Special(RedoxFocusEvent { focused: ev.a > 0 }),
                        &mut (),
                    ),
                    _ => {}
                }
            }
        }
    }

    fn register(&mut self, poll: &mut Poll, token_factory: &mut TokenFactory) -> calloop::Result<()> {
        self.source.register(poll, token_factory)
    }

    fn reregister(&mut self, poll: &mut Poll, token_factory: &mut TokenFactory) -> calloop::Result<()> {
        self.source.reregister(poll, token_factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.source.unregister(poll)
    }
}

